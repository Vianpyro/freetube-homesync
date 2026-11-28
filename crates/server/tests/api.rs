mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use common::TestIdp;
use ftsync_server::api::{AppState, router};
use ftsync_server::auth::{AuthConfig, Verifier};
use ftsync_server::config::ServerConfig;
use ftsync_server::store::Store;
use serde_json::{Value, json};
use tower::ServiceExt;

const ISS: &str = "https://idp.example";
const AUD: &str = "freetube";

fn env(extra: &[(&str, &str)]) -> HashMap<String, String> {
    let mut m: HashMap<String, String> = [("FTSYNC_ISSUER", ISS), ("FTSYNC_CLIENT_ID", AUD)]
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect();
    m.extend(extra.iter().map(|(k, v)| ((*k).into(), (*v).into())));
    m
}

fn config(extra: &[(&str, &str)]) -> Result<ServerConfig, String> {
    let m = env(extra);
    ServerConfig::from_env(|k| m.get(k).cloned())
}

struct App {
    idp: TestIdp,
    app: Router,
}

fn build(extra: &[(&str, &str)], required_claim: Option<(String, String)>) -> App {
    let cfg = config(extra).unwrap();
    let idp = TestIdp::new();
    let verifier = Verifier::with_jwks(
        AuthConfig {
            issuer: ISS.into(),
            audience: AUD.into(),
            required_claim,
        },
        idp.jwks.clone(),
    );
    let state = AppState::new(
        Arc::new(Store::open_in_memory().unwrap()),
        Arc::new(verifier),
        Arc::new(cfg),
    );
    App {
        idp,
        app: router(state),
    }
}

#[tokio::test(start_paused = true)]
async fn pushes_beyond_the_global_slots_wait_then_get_429() {
    let idp = TestIdp::new();
    let verifier = Verifier::with_jwks(
        AuthConfig {
            issuer: ISS.into(),
            audience: AUD.into(),
            required_claim: None,
        },
        idp.jwks.clone(),
    );
    let state = AppState::new(
        Arc::new(Store::open_in_memory().unwrap()),
        Arc::new(verifier),
        Arc::new(config(&[]).unwrap()),
    );
    let slots = state.push_slots.clone();
    let a = App {
        idp,
        app: router(state),
    };
    let t = a.token("alice");
    let busy = slots
        .acquire_many(u32::try_from(ftsync_server::api::PUSH_SLOTS).unwrap())
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let (s, v) = a.post(&t, push_body(vec![history("a")])).await;
    assert_eq!(
        (s, error_code(&v)),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(5));
    drop(busy);
    assert_eq!(
        a.post(&t, push_body(vec![history("a")])).await.0,
        StatusCode::OK
    );
}

fn app(extra: &[(&str, &str)]) -> App {
    build(extra, None)
}

fn exp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600
}

impl App {
    fn token(&self, sub: &str) -> String {
        self.idp
            .token(json!({"iss": ISS, "aud": AUD, "sub": sub, "exp": exp()}))
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, headers, body)
    }

    async fn get(&self, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut b = Request::get(uri);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let (s, _, v) = self.send(b.body(Body::empty()).unwrap()).await;
        (s, v)
    }

    async fn post(&self, token: &str, body: String) -> (StatusCode, Value) {
        let req = Request::post("/v1/changes")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let (s, _, v) = self.send(req).await;
        (s, v)
    }
}

fn change(collection: &str, parent: Option<&str>, id: &str, doc: Value) -> Value {
    json!({
        "id": uuid::Uuid::new_v4(),
        "key": {"collection": collection, "parent": parent, "id": id},
        "doc": doc, "changed_at": 10,
        "device_id": uuid::Uuid::new_v4(),
    })
}

fn push_body(changes: Vec<Value>) -> String {
    json!({"client_version": "0.1", "changes": changes}).to_string()
}

fn history(id: &str) -> Value {
    change("history", None, id, json!({"title": "t"}))
}

fn error_code(v: &Value) -> &str {
    v["error"].as_str().unwrap()
}

#[tokio::test]
async fn healthz_and_config_are_anonymous() {
    let a = app(&[("FTSYNC_MAX_BODY_BYTES", "1234")]);
    let (s, v) = a.get("/healthz", None).await;
    assert_eq!((s, v), (StatusCode::OK, Value::String("ok".into())));
    let (s, mut v) = a.get("/v1/config", None).await;
    assert_eq!(s, StatusCode::OK);
    let epoch = v.as_object_mut().unwrap().remove("epoch").unwrap();
    assert_ne!(epoch, json!(uuid::Uuid::nil()));
    assert_eq!(
        v,
        json!({
            "issuer": ISS, "client_id": AUD, "api_version": 1,
            "max_body_bytes": 1234, "max_changes_per_push": 5000, "max_pull_limit": 5000,
            "max_key_chars": 2048, "max_doc_bytes": 65536,
        })
    );
}

#[tokio::test]
async fn every_server_start_has_a_new_epoch_shared_by_config_and_pull() {
    let a = app(&[]);
    let (_, config) = a.get("/v1/config", None).await;
    let (_, page) = a.get("/v1/changes", Some(&a.token("alice"))).await;
    assert_eq!(config["epoch"], page["epoch"]);
    let (_, other) = app(&[]).get("/v1/config", None).await;
    assert_ne!(config["epoch"], other["epoch"]);
}

#[tokio::test]
async fn a_cursor_past_the_server_counter_is_409() {
    let a = app(&[]);
    let t = a.token("alice");
    let (s, v) = a.get("/v1/changes?since=1", Some(&t)).await;
    assert_eq!((s, error_code(&v)), (StatusCode::CONFLICT, "cursor_ahead"));
    a.post(&t, push_body(vec![history("a")])).await;
    assert_eq!(
        a.get("/v1/changes?since=1", Some(&t)).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn changes_without_valid_token_is_401_with_www_authenticate() {
    let a = app(&[]);
    let anon = Request::get("/v1/changes").body(Body::empty()).unwrap();
    let (s, h, v) = a.send(anon).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(h[header::WWW_AUTHENTICATE], "Bearer");
    assert_eq!(error_code(&v), "unauthorized");
    for bad in [
        "Basic abc",
        "Bearer",
        "Bearer ",
        "Bearer a b",
        "Bearer garbage",
    ] {
        let req = Request::get("/v1/changes")
            .header(header::AUTHORIZATION, bad)
            .body(Body::empty())
            .unwrap();
        assert_eq!(a.send(req).await.0, StatusCode::UNAUTHORIZED, "{bad}");
    }
}

#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let a = app(&[]);
    let req = Request::get("/v1/changes")
        .header(
            header::AUTHORIZATION,
            format!("bEaReR {}", a.token("alice")),
        )
        .body(Body::empty())
        .unwrap();
    assert_eq!(a.send(req).await.0, StatusCode::OK);
}

#[tokio::test]
async fn wrong_audience_token_is_401() {
    let a = app(&[]);
    let t = a
        .idp
        .token(json!({"iss": ISS, "aud": "other", "sub": "x", "exp": exp()}));
    assert_eq!(
        a.get("/v1/changes", Some(&t)).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn missing_required_claim_is_403() {
    let a = build(&[], Some(("groups".into(), "sync".into())));
    let (s, v) = a.get("/v1/changes", Some(&a.token("x"))).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&v), "forbidden");
}

#[tokio::test]
async fn push_then_pull_roundtrip() {
    let a = app(&[]);
    let t = a.token("alice");
    let (s, v) = a
        .post(&t, push_body(vec![history("v1"), history("v2")]))
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["seq"], 2);
    assert_eq!(v["superseded"], json!([]));

    let (s, v) = a.get("/v1/changes?since=0", Some(&t)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["changes"].as_array().unwrap().len(), 2);
    assert_eq!(
        (v["next"].as_i64(), v["more"].as_bool()),
        (Some(2), Some(false))
    );

    // another user sees nothing
    let (_, v) = a.get("/v1/changes", Some(&a.token("bob"))).await;
    assert_eq!(v["changes"], json!([]));
}

#[tokio::test]
async fn pull_paginates_with_limit() {
    let a = app(&[]);
    let t = a.token("alice");
    a.post(&t, push_body(vec![history("a")])).await;
    a.post(&t, push_body(vec![history("b")])).await;
    let (_, v) = a.get("/v1/changes?since=0&limit=1", Some(&t)).await;
    assert_eq!(v["changes"].as_array().unwrap().len(), 1);
    assert_eq!(v["more"], true);
}

#[tokio::test]
async fn pull_query_is_validated() {
    let a = app(&[]);
    let t = a.token("alice");
    for q in [
        "limit=0",
        "limit=5001",
        "limit=-1",
        "limit=abc",
        "since=-1",
        "since=x",
    ] {
        let (s, v) = a.get(&format!("/v1/changes?{q}"), Some(&t)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{q}");
        assert_eq!(error_code(&v), "invalid_request");
    }
    for q in ["limit=1", "limit=5000", "since=0"] {
        let (s, _) = a.get(&format!("/v1/changes?{q}"), Some(&t)).await;
        assert_eq!(s, StatusCode::OK, "{q}");
    }
}

#[tokio::test]
async fn invalid_changes_are_rejected_one_by_one_and_the_rest_applied() {
    let a = app(&[]);
    let t = a.token("alice");
    let long = "x".repeat(2049);
    let big = json!({"k": "x".repeat(65_536)});
    let cases = vec![
        change("playlist_items", None, "i", json!({})),
        change("subscriptions", None, "i", json!({})),
        change("history", Some("p"), "i", json!({})),
        change("history", None, "", json!({})),
        change("history", None, &long, json!({})),
        change("playlist_items", Some(""), "i", json!({})),
        change("playlist_items", Some(&long), "i", json!({})),
        change("history", None, "i", big),
        change("history", None, "i", json!("a bare string")),
        change("settings", None, "i", json!([1])),
    ];
    for (n, bad) in cases.into_iter().enumerate() {
        let (s, v) = a
            .post(&t, push_body(vec![history(&format!("ok{n}")), bad.clone()]))
            .await;
        assert_eq!(s, StatusCode::OK, "{bad}");
        assert_eq!(v["rejected"], json!([bad["id"]]), "{bad}");
        assert_eq!(v["seq"], n + 1, "{bad}");
    }
}

#[tokio::test]
async fn a_rejected_change_id_is_not_remembered_as_seen() {
    let a = app(&[]);
    let t = a.token("alice");
    let mut c = change("history", None, "", json!({}));
    let (_, v) = a.post(&t, push_body(vec![c.clone()])).await;
    assert_eq!(
        (v["seq"].as_i64(), v["rejected"].as_array().map(Vec::len)),
        (Some(0), Some(1))
    );
    c["key"]["id"] = json!("fixed");
    let (_, v) = a.post(&t, push_body(vec![c])).await;
    assert_eq!(
        (v["seq"].as_i64(), v["rejected"].clone()),
        (Some(1), json!([]))
    );
}

#[tokio::test]
async fn valid_boundaries_are_accepted() {
    let a = app(&[]);
    let t = a.token("alice");
    let ok = vec![
        change("history", None, &"x".repeat(2048), json!({})),
        change("search_history", None, &"q".repeat(300), json!({})),
        change("history", None, "é", json!(null)),
        change("playlist_items", Some("p"), "i", json!({})),
        change("playlist_items", Some("p"), "s", json!("a bare string")),
        change("playlist_items", Some("p"), "a", json!([1])),
        change("subscriptions", Some(&"p".repeat(2048)), "i", json!(7)),
        change("history", None, "big", json!({"k": "x".repeat(65_000)})),
    ];
    let (s, v) = a.post(&t, push_body(ok)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        (v["seq"].as_i64(), v["rejected"].clone()),
        (Some(8), json!([]))
    );
}

#[tokio::test]
async fn malformed_bodies_are_400_not_422() {
    let a = app(&[]);
    let t = a.token("alice");
    let no_doc = push_body(vec![history("a")]).replace(r#""doc":{"title":"t"},"#, "");
    let extra = push_body(vec![]).replace(r#""changes""#, r#""x":1,"changes""#);
    assert!(!no_doc.contains(r#""doc""#) && extra.contains(r#""x":1"#));
    for body in [
        "not json",
        "{}",
        r#"{"client_version":1,"changes":[]}"#,
        &no_doc,
        &extra,
    ] {
        let (s, v) = a.post(&t, body.into()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(error_code(&v), "invalid_request");
    }
}

#[tokio::test]
async fn too_many_changes_is_413() {
    let a = app(&[]);
    let t = a.token("alice");
    let at_limit: Vec<Value> = (0..5000).map(|i| history(&i.to_string())).collect();
    assert_eq!(a.post(&t, push_body(at_limit)).await.0, StatusCode::OK);
    let over: Vec<Value> = (0..5001).map(|i| history(&format!("o{i}"))).collect();
    let (s, v) = a.post(&t, push_body(over)).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_code(&v), "payload_too_large");
}

#[tokio::test]
async fn oversized_body_is_413() {
    let a = app(&[("FTSYNC_MAX_BODY_BYTES", "1000")]);
    let t = a.token("alice");
    let body = push_body(vec![change(
        "history",
        None,
        "i",
        json!({"k": "x".repeat(2000)}),
    )]);
    let (s, v) = a.post(&t, body).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_code(&v), "payload_too_large");
}

#[tokio::test]
async fn quota_exceeded_is_507() {
    let a = app(&[("FTSYNC_QUOTA_ENTRIES", "1")]);
    let t = a.token("alice");
    let (s, v) = a
        .post(&t, push_body(vec![history("a"), history("b")]))
        .await;
    assert_eq!(s, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(error_code(&v), "quota_exceeded");
}

#[tokio::test]
async fn user_rate_limit_is_429() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_USER", "2")]);
    let t = a.token("alice");
    assert_eq!(a.get("/v1/changes", Some(&t)).await.0, StatusCode::OK);
    assert_eq!(a.get("/v1/changes", Some(&t)).await.0, StatusCode::OK);
    let (s, v) = a.get("/v1/changes", Some(&t)).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_code(&v), "rate_limited");
    // other users are unaffected
    assert_eq!(
        a.get("/v1/changes", Some(&a.token("bob"))).await.0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn ip_limit_applies_before_authentication_and_to_anonymous_routes() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_IP", "2")]);
    assert_eq!(a.get("/healthz", None).await.0, StatusCode::OK);
    assert_eq!(a.get("/v1/config", None).await.0, StatusCode::OK);
    // no token at all: 429, not 401
    let (s, v) = a.get("/v1/changes", None).await;
    assert_eq!(s, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(error_code(&v), "rate_limited");
}

fn from_peer(uri: &str, peer: &str, header: Option<(&str, &str)>) -> Request<Body> {
    let mut b = Request::get(uri);
    if let Some((k, v)) = header {
        b = b.header(k, v);
    }
    let mut req = b.body(Body::empty()).unwrap();
    let addr: SocketAddr = peer.parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    req
}

#[tokio::test]
async fn ip_is_the_peer_address_by_default() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_IP", "1")]);
    let go = |peer, h| a.send(from_peer("/healthz", peer, h));
    assert_eq!(go("10.0.0.1:1", None).await.0, StatusCode::OK);
    assert_eq!(go("10.0.0.2:1", None).await.0, StatusCode::OK);
    // same address, other port: same bucket; header ignored when not configured
    assert_eq!(
        go("10.0.0.1:2", Some(("x-real-ip", "9.9.9.9"))).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn ip_comes_from_the_configured_header_when_parsable() {
    let a = app(&[
        ("FTSYNC_RATE_PER_MIN_IP", "1"),
        ("FTSYNC_REAL_IP_HEADER", "X-Real-IP"),
    ]);
    let go = |peer, h| a.send(from_peer("/healthz", peer, Some(("x-real-ip", h))));
    assert_eq!(go("10.0.0.1:1", "1.1.1.1").await.0, StatusCode::OK);
    assert_eq!(go("10.0.0.1:1", "2.2.2.2").await.0, StatusCode::OK);
    assert_eq!(
        go("10.0.0.9:1", "1.1.1.1").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    // unparsable header: falls back to the peer
    assert_eq!(go("10.0.0.5:1", "nope").await.0, StatusCode::OK);
    assert_eq!(go("10.0.0.6:1", "nope").await.0, StatusCode::OK);
    assert_eq!(
        go("10.0.0.5:1", "nope").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn without_connect_info_everyone_shares_one_ip_bucket() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_IP", "1")]);
    assert_eq!(a.get("/healthz", None).await.0, StatusCode::OK);
    assert_eq!(
        a.get("/healthz", None).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn unknown_route_is_404() {
    let a = app(&[]);
    assert_eq!(a.get("/nope", None).await.0, StatusCode::NOT_FOUND);
}

#[test]
fn config_from_env_defaults_and_required_vars() {
    let c = config(&[]).unwrap();
    assert_eq!(c.bind, "0.0.0.0:8080".parse().unwrap());
    assert_eq!(c.db_path.to_str(), Some("/data/ftsync.sqlite3"));
    assert_eq!(
        (c.issuer.as_str(), c.client_id.as_str(), c.audience.as_str()),
        (ISS, AUD, AUD)
    );
    assert_eq!(c.required_claim, None);
    assert_eq!(c.real_ip_header, None);
    assert_eq!(
        (
            c.max_body_bytes,
            c.quota_entries,
            c.rate_per_min_user,
            c.rate_per_min_ip
        ),
        (8_388_608, 500_000, 120, 300)
    );
}

#[test]
fn config_from_env_reads_overrides() {
    let c = config(&[
        ("FTSYNC_BIND", "127.0.0.1:9"),
        ("FTSYNC_DB", "/tmp/x.db"),
        ("FTSYNC_AUDIENCE", "aud2"),
        ("FTSYNC_REQUIRED_CLAIM", "groups=sync"),
        ("FTSYNC_MAX_BODY_BYTES", "10"),
        ("FTSYNC_QUOTA_ENTRIES", "11"),
        ("FTSYNC_RATE_PER_MIN_USER", "12"),
        ("FTSYNC_RATE_PER_MIN_IP", "13"),
        ("FTSYNC_REAL_IP_HEADER", "X-Real-IP"),
    ])
    .unwrap();
    assert_eq!(c.bind, "127.0.0.1:9".parse().unwrap());
    assert_eq!(c.db_path.to_str(), Some("/tmp/x.db"));
    assert_eq!(c.audience, "aud2");
    assert_eq!(c.required_claim, Some(("groups".into(), "sync".into())));
    assert_eq!(
        (
            c.max_body_bytes,
            c.quota_entries,
            c.rate_per_min_user,
            c.rate_per_min_ip
        ),
        (10, 11, 12, 13)
    );
    assert_eq!(c.real_ip_header.as_deref(), Some("X-Real-IP"));
}

#[test]
fn config_from_env_rejects_bad_values_naming_the_variable() {
    let err = ServerConfig::from_env(|_| None).unwrap_err();
    assert!(err.contains("FTSYNC_ISSUER"), "{err}");
    let err =
        ServerConfig::from_env(|k| (k == "FTSYNC_ISSUER").then(|| ISS.to_owned())).unwrap_err();
    assert!(err.contains("FTSYNC_CLIENT_ID"), "{err}");
    let bad: [(&str, &str); 10] = [
        ("FTSYNC_ISSUER", "http://idp.example"),
        ("FTSYNC_CLIENT_ID", ""),
        ("FTSYNC_BIND", "nope"),
        ("FTSYNC_MAX_BODY_BYTES", "-1"),
        ("FTSYNC_QUOTA_ENTRIES", "x"),
        ("FTSYNC_RATE_PER_MIN_USER", "0"),
        ("FTSYNC_RATE_PER_MIN_IP", "abc"),
        ("FTSYNC_REQUIRED_CLAIM", "novalue"),
        ("FTSYNC_REQUIRED_CLAIM", "=v"),
        ("FTSYNC_REQUIRED_CLAIM", "n="),
    ];
    for (name, value) in bad {
        let err = config(&[(name, value)]).unwrap_err();
        assert!(err.contains(name), "{name}={value}: {err}");
    }
}

#[test]
fn config_empty_optional_vars_count_as_unset() {
    let c = config(&[
        ("FTSYNC_REAL_IP_HEADER", ""),
        ("FTSYNC_REQUIRED_CLAIM", ""),
        ("FTSYNC_AUDIENCE", ""),
    ])
    .unwrap();
    assert_eq!(
        (c.real_ip_header, c.required_claim, c.audience.as_str()),
        (None, None, AUD)
    );
}

#[test]
fn errors_map_to_fixed_codes_without_echoing_anything() {
    use axum::response::IntoResponse;
    use ftsync_server::api::ApiError;
    use ftsync_server::auth::AuthError;
    use ftsync_server::store::StoreError;

    let status = |e: ApiError| e.into_response().status();
    assert_eq!(
        status(AuthError::Jwks.into()),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(status(AuthError::Invalid.into()), StatusCode::UNAUTHORIZED);
    assert_eq!(status(AuthError::Forbidden.into()), StatusCode::FORBIDDEN);
    assert_eq!(
        status(StoreError::QuotaExceeded.into()),
        StatusCode::INSUFFICIENT_STORAGE
    );
    assert_eq!(status(StoreError::CursorAhead.into()), StatusCode::CONFLICT);
    let sqlite = StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows);
    assert_eq!(status(sqlite.into()), StatusCode::INTERNAL_SERVER_ERROR);
}

// ---- review round 1 ----

#[tokio::test]
async fn unauthenticated_oversized_body_is_401_not_413() {
    let a = app(&[("FTSYNC_MAX_BODY_BYTES", "1000")]);
    let req = Request::post("/v1/changes")
        .body(Body::from("x".repeat(5000)))
        .unwrap();
    let (s, _, v) = a.send(req).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&v), "unauthorized");
}

#[tokio::test(start_paused = true)]
async fn a_body_that_never_completes_times_out_with_408() {
    let a = app(&[]);
    let never = futures_util::stream::pending::<Result<axum::body::Bytes, std::io::Error>>();
    let req = Request::post("/v1/changes")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", a.token("alice")),
        )
        .body(Body::from_stream(never))
        .unwrap();
    let (s, _, v) = a.send(req).await;
    assert_eq!(s, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_code(&v), "timeout");
}

#[tokio::test]
async fn not_found_and_method_not_allowed_have_json_bodies() {
    let a = app(&[]);
    let (s, _, v) = a
        .send(Request::get("/nope").body(Body::empty()).unwrap())
        .await;
    assert_eq!((s, error_code(&v)), (StatusCode::NOT_FOUND, "not_found"));
    let (s, _, v) = a
        .send(Request::post("/healthz").body(Body::empty()).unwrap())
        .await;
    assert_eq!(
        (s, error_code(&v)),
        (StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
    );
}

#[tokio::test]
async fn real_ip_header_list_uses_the_rightmost_element() {
    let a = app(&[
        ("FTSYNC_RATE_PER_MIN_IP", "1"),
        ("FTSYNC_REAL_IP_HEADER", "X-Forwarded-For"),
    ]);
    let go = |h| {
        a.send(from_peer(
            "/healthz",
            "10.0.0.1:1",
            Some(("x-forwarded-for", h)),
        ))
    };
    // the client controls the left part, the nearest proxy appended the right one
    assert_eq!(go("9.9.9.9, 1.1.1.1").await.0, StatusCode::OK);
    assert_eq!(go("9.9.9.9, 2.2.2.2").await.0, StatusCode::OK);
    assert_eq!(
        go("8.8.8.8 , 1.1.1.1 ").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn ipv6_clients_share_a_bucket_per_64_prefix() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_IP", "1")]);
    let go = |peer| a.send(from_peer("/healthz", peer, None));
    assert_eq!(go("[2001:db8:0:1::1]:1").await.0, StatusCode::OK);
    assert_eq!(
        go("[2001:db8:0:1:ffff::2]:1").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(go("[2001:db8:0:2::1]:1").await.0, StatusCode::OK);
}

#[test]
fn config_rejects_zero_sizes_and_hostless_issuer() {
    for (name, value) in [
        ("FTSYNC_MAX_BODY_BYTES", "0"),
        ("FTSYNC_QUOTA_ENTRIES", "0"),
        ("FTSYNC_ISSUER", "https://"),
        ("FTSYNC_ISSUER", "https:///path"),
    ] {
        let err = config(&[(name, value)]).unwrap_err();
        assert!(err.contains(name), "{name}={value}: {err}");
    }
}

#[derive(Clone, Default)]
struct LogBuf(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogBuf {
    fn capture(&self) -> tracing::subscriber::DefaultGuard {
        // With a single live dispatcher tracing-core caches callsite interest from whichever
        // thread registers a callsite first, so a parallel test could disable our events.
        // A second, permanent dispatcher keeps the per-event check.
        static PIN: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
        PIN.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
        let me = self.clone();
        let sub = tracing_subscriber::fmt()
            .json()
            .with_writer(move || me.clone())
            .finish();
        tracing::subscriber::set_default(sub)
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn access_log_names_the_user_even_on_errors_and_never_the_token() {
    let logs = LogBuf::default();
    let _guard = logs.capture();
    let a = app(&[("FTSYNC_RATE_PER_MIN_USER", "1")]);
    let t = a.token("alice");
    assert_eq!(
        a.get("/v1/changes?limit=0", Some(&t)).await.0,
        StatusCode::BAD_REQUEST
    );
    let line = logs.text();
    assert!(
        line.contains(r#""status":400"#) && line.contains(r#""user_id":1"#),
        "{line}"
    );
    assert!(line.contains("/v1/changes"), "{line}");
    // second call: user rate limit, still attributed
    assert_eq!(
        a.get("/v1/changes", Some(&t)).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
    let line = logs.text();
    assert!(
        line.contains(r#""status":429"#) && line.matches(r#""user_id":1"#).count() == 2,
        "{line}"
    );
    assert_eq!(a.get("/v1/changes", None).await.0, StatusCode::UNAUTHORIZED);
    let all = logs.text();
    assert_eq!(all.matches("user_id").count(), 2, "{all}");
    assert!(!all.contains(&t));
}

#[test]
fn sqlite_errors_are_logged_with_their_message() {
    use ftsync_server::api::ApiError;
    use ftsync_server::store::StoreError;
    let logs = LogBuf::default();
    let _guard = logs.capture();
    let _ = ApiError::from(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows));
    assert!(
        logs.text().contains("Query returned no rows"),
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn a_failing_body_stream_is_400() {
    let a = app(&[]);
    let broken =
        futures_util::stream::iter([Err::<axum::body::Bytes, _>(std::io::Error::other("x"))]);
    let req = Request::post("/v1/changes")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", a.token("alice")),
        )
        .body(Body::from_stream(broken))
        .unwrap();
    assert_eq!(a.send(req).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ipv4_mapped_addresses_keep_their_ipv4_bucket() {
    let a = app(&[("FTSYNC_RATE_PER_MIN_IP", "1")]);
    let go = |peer| a.send(from_peer("/healthz", peer, None));
    assert_eq!(go("[::ffff:10.0.0.1]:1").await.0, StatusCode::OK);
    assert_eq!(go("[::ffff:10.0.0.2]:1").await.0, StatusCode::OK);
    assert_eq!(go("10.0.0.1:1").await.0, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        go("[::ffff:10.0.0.2]:2").await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn config_advertises_the_issuer_discovered_from_the_idp() {
    let idp = TestIdp::new();
    let s = common::stub(
        |b| json!({"issuer": format!("{b}/"), "jwks_uri": format!("{b}/jwks")}).to_string(),
        &idp.jwks,
    )
    .await;
    let auth = AuthConfig {
        issuer: s.base.clone(),
        audience: AUD.into(),
        required_claim: None,
    };
    let verifier = Verifier::discover(auth, reqwest::Client::new())
        .await
        .unwrap();
    let mut cfg = config(&[]).unwrap();
    cfg.issuer = s.base.clone();
    let state = AppState::new(
        Arc::new(Store::open_in_memory().unwrap()),
        Arc::new(verifier),
        Arc::new(cfg),
    );
    let a = App {
        idp,
        app: router(state),
    };
    let (status, v) = a.get("/v1/config", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v["issuer"], format!("{}/", s.base));
}
