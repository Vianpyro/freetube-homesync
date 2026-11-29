//! OIDC login against a mini identity provider on 127.0.0.1; the "browser" is a reqwest GET.
mod common;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use axum::Router;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use common::idp::*;
use ftsync_client::{
    auth::{AuthError, OidcTokens, SecretStore, Slot, logout},
    server::{HttpServer, SyncError, SyncServer, TokenSource},
};
use ftsync_core::ServerInfo;
use serde_json::json;
use url::Url;

/// A listener that counts every request it receives; the URL points at it.
async fn sink() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = Router::new().fallback(async move || {
        counter.fetch_add(1, Ordering::SeqCst);
        "{}"
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/stolen", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, hits)
}

fn redirect_uri(authorize_url: &str) -> String {
    let url = Url::parse(authorize_url).unwrap();
    let pairs: HashMap<_, _> = url.query_pairs().into_owned().collect();
    pairs["redirect_uri"].clone()
}

#[tokio::test]
async fn login_full_flow_stores_refresh_token() {
    let (idp, info) = idp().await;
    let page = Page::default();
    let store = Mem::default();
    let tokens = OidcTokens::login(&info, store.clone(), 0, browser(&page))
        .await
        .unwrap();
    assert_eq!(store.value().as_deref(), Some("rt-1"));
    assert_eq!(landed(&page).await, (200, SUCCESS_PAGE.into()));
    // the access token from the exchange is served from memory (default lifetime 300 s)
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants(), vec!["authorization_code"]);

    let q = idp.authorize_queries.lock().unwrap()[0].clone();
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["scope"], "openid offline_access");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(URL_SAFE_NO_PAD.decode(&q["state"]).unwrap().len(), 32);
    let redirect = Url::parse(&q["redirect_uri"]).unwrap();
    assert_eq!(
        (redirect.scheme(), redirect.host_str(), redirect.path()),
        ("http", Some("127.0.0.1"), "/callback")
    );
    assert_ne!(redirect.port(), Some(0));
}

#[tokio::test]
async fn pkce_verifier_matches_challenge() {
    let (idp, info) = idp().await;
    let page = Page::default();
    OidcTokens::login(&info, Mem::default(), 0, browser(&page))
        .await
        .unwrap();
    OidcTokens::login(&info, Mem::default(), 0, browser(&page))
        .await
        .unwrap();
    let pkce = idp.pkce.lock().unwrap().clone();
    assert_eq!(pkce.len(), 2);
    for (challenge, verifier) in &pkce {
        assert_eq!(URL_SAFE_NO_PAD.decode(verifier).unwrap().len(), 64);
        assert_eq!(&s256(verifier), challenge);
    }
    assert_ne!(pkce[0].1, pkce[1].1, "a fresh verifier per login");
}

#[tokio::test]
async fn state_mismatch_is_rejected() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.tamper_state = true);
    let page = Page::default();
    let err = OidcTokens::login(&info, Mem::default(), 0, browser(&page)).await;
    assert!(matches!(err, Err(AuthError::StateMismatch)));
    assert_ne!(landed(&page).await.1, SUCCESS_PAGE);
    assert!(idp.grants().is_empty(), "the code is never exchanged");
}

#[tokio::test]
async fn forged_callback_without_state_is_rejected() {
    let (idp, info) = idp().await;
    let page = Page::default();
    let forger = {
        let page = page.clone();
        move |url: &str| {
            let forged = format!("{}?code=evil", redirect_uri(url));
            *page.lock().unwrap() = Some(tokio::spawn(async move {
                let r = reqwest::get(forged).await.unwrap();
                (r.status().as_u16(), r.text().await.unwrap())
            }));
            true
        }
    };
    let err = OidcTokens::login(&info, Mem::default(), 0, forger).await;
    assert!(matches!(err, Err(AuthError::StateMismatch)));
    let (status, body) = landed(&page).await;
    assert_eq!(status, 400);
    assert!(!body.contains("evil") && body != SUCCESS_PAGE);
    assert!(idp.grants().is_empty());
}

#[tokio::test]
async fn denied_login_does_not_echo_the_provider() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.deny = true);
    let page = Page::default();
    let err = OidcTokens::login(&info, Mem::default(), 0, browser(&page)).await;
    assert!(matches!(err, Err(AuthError::Denied)));
    assert!(!landed(&page).await.1.contains("secret"));
}

#[tokio::test]
async fn non_callback_paths_are_ignored() {
    let (_idp, info) = idp().await;
    let page = Page::default();
    let probes = Arc::new(Mutex::new(Vec::new()));
    let open = {
        let (page, probes) = (page.clone(), probes.clone());
        move |url: &str| {
            let (url, probes) = (url.to_owned(), probes.clone());
            *page.lock().unwrap() = Some(tokio::spawn(async move {
                let callback = redirect_uri(&url);
                let other = callback.replace("/callback", "/favicon.ico");
                let http = reqwest::Client::new();
                for r in [
                    http.get(&other).send().await.unwrap(),
                    http.post(&callback).send().await.unwrap(),
                ] {
                    probes.lock().unwrap().push(r.status().as_u16());
                }
                let r = reqwest::get(url).await.unwrap();
                (r.status().as_u16(), r.text().await.unwrap())
            }));
            true
        }
    };
    let store = Mem::default();
    OidcTokens::login(&info, store.clone(), 0, open)
        .await
        .unwrap();
    assert_eq!(*probes.lock().unwrap(), vec![404, 404]);
    assert_eq!(landed(&page).await, (200, SUCCESS_PAGE.into()));
    assert_eq!(store.value().as_deref(), Some("rt-1"));
}

#[tokio::test]
async fn login_without_refresh_token_fails() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.no_refresh = true);
    let store = Mem::default();
    let err = OidcTokens::login(&info, store.clone(), 0, browser(&Page::default())).await;
    assert!(matches!(err, Err(AuthError::NoRefreshToken)));
    assert_eq!(store.value(), None);
}

#[tokio::test]
async fn rejected_code_exchange_carries_only_the_status() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.token_status = Some(400));
    let err = OidcTokens::login(&info, Mem::default(), 0, browser(&Page::default())).await;
    assert!(matches!(err, Err(AuthError::Rejected(400))));
}

#[tokio::test]
async fn fixed_port_is_the_redirect_port() {
    let (idp, info) = idp().await;
    let port = {
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        free.local_addr().unwrap().port()
    };
    OidcTokens::login(&info, Mem::default(), port, browser(&Page::default()))
        .await
        .unwrap();
    let q = idp.authorize_queries.lock().unwrap()[0].clone();
    assert_eq!(
        q["redirect_uri"],
        format!("http://127.0.0.1:{port}/callback")
    );
}

#[tokio::test]
async fn occupied_port_is_port_in_use() {
    let (idp, info) = idp().await;
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let opened = AtomicBool::new(false);
    let err = OidcTokens::login(&info, Mem::default(), port, |_: &str| {
        opened.store(true, Ordering::SeqCst);
        true
    })
    .await;
    assert!(matches!(err, Err(AuthError::PortInUse(p)) if p == port));
    assert!(
        !opened.load(Ordering::SeqCst),
        "browser opened without a callback server"
    );
    assert!(idp.authorize_queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn timeout_when_browser_never_returns() {
    let (_idp, info) = idp().await;
    let started = std::sync::Mutex::new(None);
    // discovery runs in real time; the clock stops once the "browser" is opened
    let open = |_: &str| {
        tokio::time::pause();
        *started.lock().unwrap() = Some(tokio::time::Instant::now());
        false
    };
    let err = OidcTokens::login(&info, Mem::default(), 0, open).await;
    assert!(matches!(err, Err(AuthError::Timeout)));
    let waited = started.lock().unwrap().unwrap().elapsed();
    assert!(waited >= std::time::Duration::from_secs(300), "{waited:?}");
}

async fn resumed(idp: &Idp, info: &ServerInfo) -> (OidcTokens<Mem>, Mem) {
    let store = Mem::with(&idp.valid_refresh());
    (
        OidcTokens::resume(info, store.clone()).await.unwrap(),
        store,
    )
}

#[tokio::test]
async fn refresh_rotates_stored_token() {
    let (idp, info) = idp().await;
    // stale at once, so every forced refresh really goes to the IdP
    idp.knob(|k| k.expires_in = Some(0));
    let (tokens, store) = resumed(&idp, &info).await;
    assert_eq!(tokens.refresh().await.unwrap(), "at-1");
    assert_eq!(store.value().as_deref(), Some("rt-1"));
    // the rotated token is the one used next; rt-0 is no longer valid at the IdP
    assert_eq!(tokens.refresh().await.unwrap(), "at-2");
    assert_eq!(store.value().as_deref(), Some("rt-2"));
}

#[tokio::test]
async fn refresh_without_rotation_keeps_the_stored_token() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.no_refresh = true);
    let (tokens, store) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(store.value().as_deref(), Some("rt-0"));
}

#[tokio::test]
async fn token_is_cached_while_30_seconds_remain() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.expires_in = Some(40));
    let (tokens, _) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants().len(), 1);
}

#[tokio::test]
async fn token_close_to_expiry_is_refreshed() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.expires_in = Some(0));
    let (tokens, store) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(tokens.token().await.unwrap(), "at-2");
    assert_eq!(store.value().as_deref(), Some("rt-2"));
}

#[tokio::test]
async fn absurd_lifetime_does_not_overflow() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.expires_in = Some(u64::MAX));
    let (tokens, _) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(tokens.token().await.unwrap(), "at-1");
}

#[tokio::test]
async fn concurrent_token_calls_refresh_once() {
    let (idp, info) = idp().await;
    let (tokens, store) = resumed(&idp, &info).await;
    let (a, b) = tokio::join!(tokens.token(), tokens.token());
    assert_eq!((a.unwrap(), b.unwrap()), ("at-1".into(), "at-1".into()));
    assert_eq!(idp.grants(), vec!["refresh_token"]);
    assert_eq!(store.value().as_deref(), Some("rt-1"));
}

#[tokio::test]
async fn invalid_grant_maps_to_unauthorized() {
    let (_idp, info) = idp().await;
    let store = Mem::with("revoked");
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    assert!(matches!(tokens.token().await, Err(SyncError::Unauthorized)));
    assert!(matches!(
        tokens.refresh().await,
        Err(SyncError::Unauthorized)
    ));
    assert_eq!(store.value().as_deref(), Some("revoked"), "nothing cleared");
}

#[tokio::test]
async fn token_endpoint_statuses_map_to_sync_errors() {
    let (idp, info) = idp().await;
    let (tokens, store) = resumed(&idp, &info).await;
    // only an OAuth error (400 invalid_grant, 401 invalid_client) asks for a new login
    for (status, expect) in [
        (400, "Unauthorized"),
        (401, "Unauthorized"),
        (408, "Server(408)"),
        (429, "Server(429)"),
        (503, "Server(503)"),
    ] {
        idp.knob(|k| k.token_status = Some(status));
        let err = tokens.token().await.unwrap_err();
        assert_eq!(format!("{err:?}"), expect, "status {status}");
    }
    assert_eq!(store.value().as_deref(), Some("rt-0"));
}

/// Everything logged on this thread while the guard lives (tests run on a current-thread runtime).
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[tokio::test]
async fn refused_token_request_logs_only_the_oauth_error_code() {
    let (idp, info) = idp().await;
    let (tokens, _) = resumed(&idp, &info).await;
    let (logs, _guard) = Logs::capture();
    idp.knob(|k| {
        k.token_status = Some(400);
        k.token_body = Some(r#"{"error":"invalid_grant","error_description":"secret stuff"}"#);
    });
    assert!(matches!(tokens.token().await, Err(SyncError::Unauthorized)));
    let text = logs.text();
    assert!(
        text.contains("WARN") && text.contains("token endpoint refused"),
        "{text}"
    );
    assert!(
        text.contains("status=400") && text.contains("invalid_grant"),
        "{text}"
    );
    assert!(
        !text.contains("secret stuff") && !text.contains("rt-0"),
        "{text}"
    );

    idp.knob(|k| k.token_body = Some(r#"{"error":"<script>"}"#));
    let _ = tokens.token().await;
    let text = logs.text();
    assert!(
        text.contains("unknown") && !text.contains("<script>"),
        "{text}"
    );
}

#[tokio::test]
async fn token_endpoint_redirect_is_not_followed() {
    let (idp, info) = idp().await;
    let (stolen, hits) = sink().await;
    idp.knob(|k| k.token_redirect = Some(stolen));
    let err = OidcTokens::login(&info, Mem::default(), 0, browser(&Page::default())).await;
    assert!(matches!(err, Err(AuthError::Rejected(307))));
    let (tokens, _) = resumed(&idp, &info).await;
    assert!(matches!(tokens.token().await, Err(SyncError::Server(307))));
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "code or refresh token resent"
    );
}

#[tokio::test]
async fn discovery_redirect_is_not_followed() {
    let (idp, info) = idp().await;
    let (stolen, hits) = sink().await;
    idp.knob(|k| k.discovery_redirect = Some(stolen));
    assert!(discovery_error(&idp, &info).await);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unreadable_store_is_not_logged_out() {
    let (idp, info) = idp().await;
    let store = Mem::with("rt-0");
    store.broken.store(true, Ordering::SeqCst);
    let err = OidcTokens::resume(&info, store.clone()).await;
    assert!(matches!(err, Err(AuthError::Store(_))));
    store.broken.store(false, Ordering::SeqCst);
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    store.broken.store(true, Ordering::SeqCst);
    // a locked keychain is transient: retry later, do not force a new login
    assert!(matches!(
        tokens.token().await,
        Err(SyncError::Unreachable(m)) if m.contains("secret store")
    ));
    assert!(idp.grants().is_empty());
}

#[tokio::test]
async fn malformed_token_response_maps_to_protocol() {
    let (idp, info) = idp().await;
    idp.knob(|k| k.token_status = Some(200));
    let (tokens, _) = resumed(&idp, &info).await;
    assert!(matches!(tokens.token().await, Err(SyncError::Protocol)));
}

#[tokio::test]
async fn unreachable_token_endpoint_maps_to_unreachable() {
    let (idp, info) = idp().await;
    let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/token", dead.local_addr().unwrap());
    drop(dead);
    idp.knob(|k| k.token_endpoint = Some(url));
    let (tokens, _) = resumed(&idp, &info).await;
    assert!(matches!(
        tokens.token().await,
        Err(SyncError::Unreachable(_))
    ));
}

#[tokio::test]
async fn token_after_store_cleared_is_unauthorized() {
    let (idp, info) = idp().await;
    let (tokens, store) = resumed(&idp, &info).await;
    store.clear(Slot::Refresh).unwrap();
    assert!(matches!(tokens.token().await, Err(SyncError::Unauthorized)));
    assert!(idp.grants().is_empty());
}

#[tokio::test]
async fn sync_after_login_uses_persisted_access_token() {
    let (idp, info) = idp().await;
    let store = Mem::default();
    OidcTokens::login(&info, store.clone(), 0, browser(&Page::default()))
        .await
        .unwrap();
    // a new process: nothing in memory, only the keychain
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants(), vec!["authorization_code"]);
    let saved: serde_json::Value =
        serde_json::from_str(&store.slot(Slot::Access).unwrap()).unwrap();
    assert_eq!(saved["token"], "at-1");
    let exp = saved["exp"].as_i64().unwrap();
    assert!(
        (unix_now() + 295..=unix_now() + 300).contains(&exp),
        "{exp}"
    );
}

#[tokio::test]
async fn refresh_persists_the_new_access_token() {
    let (idp, info) = idp().await;
    let (tokens, store) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
    let again = OidcTokens::resume(&info, store.clone()).await.unwrap();
    assert_eq!(again.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants(), vec!["refresh_token"]);
}

#[tokio::test]
async fn expired_or_corrupt_persisted_access_token_is_refreshed() {
    let (idp, info) = idp().await;
    for saved in [
        json!({"token": "old", "exp": unix_now() + 29}).to_string(),
        "not json".to_owned(),
    ] {
        let store = Mem::with(&idp.valid_refresh());
        store.set(Slot::Access, &saved).unwrap();
        let tokens = OidcTokens::resume(&info, store).await.unwrap();
        assert_ne!(tokens.token().await.unwrap(), "old");
    }
    assert_eq!(idp.grants().len(), 2);
}

#[tokio::test]
async fn refresh_waits_for_nbf() {
    let (idp, info) = idp().await;
    idp.knob(|k| {
        k.nbf_in = Some(3600);
        k.expires_in = Some(0);
    });
    let store = Mem::default();
    OidcTokens::login(&info, store.clone(), 0, browser(&Page::default()))
        .await
        .unwrap();
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    for early in [tokens.token().await, tokens.refresh().await] {
        assert!(
            matches!(&early, Err(SyncError::Unreachable(m)) if m == "refresh token not yet valid"),
            "{early:?}"
        );
    }
    assert_eq!(idp.grants(), vec!["authorization_code"], "IdP never called");
    assert_eq!(store.value(), Some(idp.valid_refresh()), "not revoked");
}

#[tokio::test]
async fn refresh_after_nbf_works() {
    let (idp, info) = idp().await;
    idp.knob(|k| {
        k.nbf_in = Some(-10);
        k.expires_in = Some(0);
    });
    let store = Mem::default();
    OidcTokens::login(&info, store.clone(), 0, browser(&Page::default()))
        .await
        .unwrap();
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    assert_eq!(tokens.token().await.unwrap(), "at-2");
    assert_eq!(idp.grants(), vec!["authorization_code", "refresh_token"]);
    assert_eq!(store.value(), Some(idp.valid_refresh()));
}

const REFUSED: &str = "access token refused, retrying";

#[tokio::test]
async fn forced_refresh_with_valid_access_token_does_not_burn_refresh_token() {
    let (idp, info) = idp().await;
    // a refresh token that must not be used for an hour
    idp.knob(|k| k.nbf_in = Some(3600));
    let store = Mem::default();
    let tokens = OidcTokens::login(&info, store.clone(), 0, browser(&Page::default()))
        .await
        .unwrap();
    // the sync server said 401 although at-1 has 300 s left: drop it and retry, transiently
    assert!(matches!(tokens.refresh().await, Err(SyncError::Unreachable(m)) if m == REFUSED));
    assert_eq!(store.slot(Slot::Access), None, "refused token forgotten");
    // the next token goes through renew, still behind the nbf gate
    assert!(matches!(
        tokens.token().await,
        Err(SyncError::Unreachable(m)) if m == "refresh token not yet valid"
    ));
    assert_eq!(idp.grants(), vec!["authorization_code"]);
    assert_eq!(store.value(), Some(idp.valid_refresh()));
}

#[tokio::test]
async fn sync_server_401_on_a_fresh_access_token_retries_with_a_new_one() {
    let (idp, info) = idp().await;
    let store = Mem::with("rt-0");
    let saved = json!({"token": "at-old", "exp": unix_now() + 300}).to_string();
    store.set(Slot::Access, &saved).unwrap();
    let sync = common::Stub::default();
    let url = sync.serve().await;
    sync.queue(
        "/v1/changes",
        &[(401, "{}"), (200, r#"{"seq":7,"superseded":[]}"#)],
    );
    let tokens = OidcTokens::resume(&info, store.clone()).await.unwrap();
    let server = HttpServer::new(&url, tokens).unwrap();

    let first = server.push(&[]).await;
    assert!(
        matches!(&first, Err(SyncError::Unreachable(m)) if m == REFUSED),
        "{:?}",
        first.err()
    );
    assert_eq!(store.slot(Slot::Access), None);
    assert!(idp.grants().is_empty());

    assert_eq!(server.push(&[]).await.unwrap().seq, 7);
    assert_eq!(idp.grants(), vec!["refresh_token"]);
    assert_eq!(
        sync.hits("/v1/changes"),
        vec![Some("Bearer at-old".into()), Some("Bearer at-1".into())]
    );
}

#[tokio::test]
async fn logout_clears_both() {
    let store = Mem::with("rt-0");
    store.set(Slot::Access, "{}").unwrap();
    logout(&store).unwrap();
    assert_eq!((store.value(), store.slot(Slot::Access)), (None, None));
    logout(&store).unwrap();
}

#[tokio::test]
async fn resume_without_refresh_token_is_not_logged_in() {
    let (idp, info) = idp().await;
    let err = OidcTokens::resume(&info, Mem::default()).await;
    assert!(matches!(err, Err(AuthError::NotLoggedIn)));
    assert!(idp.grants().is_empty());
}

#[tokio::test]
async fn issuer_with_trailing_slash_discovers() {
    let (idp, mut info) = idp().await;
    let base = info.issuer.clone();
    info.issuer = format!("{base}/");
    resumed(&idp, &info).await;
    // and the other way round: the provider spells its issuer with the slash
    idp.knob(|k| k.issuer = Some(format!("{base}/")));
    info.issuer = base;
    let (tokens, _) = resumed(&idp, &info).await;
    assert_eq!(tokens.token().await.unwrap(), "at-1");
}

async fn discovery_error(idp: &Idp, info: &ServerInfo) -> bool {
    matches!(
        OidcTokens::resume(info, Mem::with(&idp.valid_refresh())).await,
        Err(AuthError::Discovery)
    )
}

#[tokio::test]
async fn discovery_issuer_mismatch_is_rejected() {
    let (idp, info) = idp().await;
    let base = info.issuer.clone();
    for issuer in [
        "https://evil.example".to_owned(),
        format!("{base}/x"),
        format!("{base}/x/"),
    ] {
        idp.knob(|k| k.issuer = Some(issuer));
        assert!(discovery_error(&idp, &info).await);
    }
}

#[tokio::test]
async fn http_endpoints_are_rejected_unless_loopback() {
    let (idp, info) = idp().await;
    let base = info.issuer.clone();
    for bad in ["http://example.com/x", "ftp://127.0.0.1/x", "not a url"] {
        idp.knob(|k| {
            *k = Knobs {
                authorization_endpoint: Some(bad.into()),
                ..Knobs::default()
            }
        });
        assert!(discovery_error(&idp, &info).await, "{bad}");
        idp.knob(|k| {
            *k = Knobs {
                token_endpoint: Some(bad.into()),
                ..Knobs::default()
            }
        });
        assert!(discovery_error(&idp, &info).await, "{bad}");
    }
    let port = Url::parse(&base).unwrap().port().unwrap();
    idp.knob(|k| {
        *k = Knobs {
            authorization_endpoint: Some("https://idp.example/authorize".into()),
            token_endpoint: Some(format!("http://localhost:{port}/token")),
            ..Knobs::default()
        }
    });
    assert!(!discovery_error(&idp, &info).await);
    // an http issuer off loopback is refused before any request is made
    let remote = ServerInfo {
        issuer: "http://idp.invalid".into(),
        ..info
    };
    assert!(discovery_error(&idp, &remote).await);
}

#[tokio::test]
async fn discovery_failure_is_reported() {
    let (idp, mut info) = idp().await;
    info.issuer = format!("{}/nowhere", info.issuer);
    assert!(discovery_error(&idp, &info).await);
}

#[tokio::test]
async fn a_process_adopts_the_access_token_another_one_renewed() {
    let (idp, info) = idp().await;
    let store = Mem::with(&idp.valid_refresh());
    let stale = json!({"token": "old", "exp": unix_now() + 29}).to_string();
    store.set(Slot::Access, &stale).unwrap();
    let a = OidcTokens::resume(&info, store.clone()).await.unwrap();
    let b = OidcTokens::resume(&info, store.clone()).await.unwrap();
    assert_eq!(a.token().await.unwrap(), "at-1");
    // B's cache still holds the expired token, and A rotated the refresh token B read.
    assert_eq!(b.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants(), vec!["refresh_token"], "B never calls the IdP");
    assert_eq!(b.token().await.unwrap(), "at-1", "and keeps it in memory");
    store.clear(Slot::Access).unwrap();
    assert_eq!(b.token().await.unwrap(), "at-1");
    assert_eq!(idp.grants().len(), 1);
}

#[tokio::test]
async fn a_refused_access_token_write_is_not_fatal() {
    let (idp, info) = idp().await;
    let store = Mem::default();
    store.refuse_access.store(true, Ordering::SeqCst);
    let tokens = OidcTokens::login(&info, store.clone(), 0, browser(&Page::default()))
        .await
        .unwrap();
    assert_eq!(
        store.value().as_deref(),
        Some("rt-1"),
        "refresh token stored"
    );
    assert_eq!(store.slot(Slot::Access), None);
    assert_eq!(tokens.token().await.unwrap(), "at-1", "kept in memory");

    let (tokens, store) = resumed(&idp, &info).await;
    store.refuse_access.store(true, Ordering::SeqCst);
    assert_eq!(tokens.token().await.unwrap(), "at-2");
    assert_eq!(tokens.token().await.unwrap(), "at-2");
    assert_eq!(store.value().as_deref(), Some("rt-2"));
    assert_eq!(idp.grants(), vec!["authorization_code", "refresh_token"]);
}
