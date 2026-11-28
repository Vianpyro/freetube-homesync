mod common;

use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use common::{Stub, TestIdp, good_doc, stub};
use ftsync_server::auth::{AuthConfig, AuthError, Verifier};
use serde_json::{Value, json};

const ISS: &str = "https://idp.example";
const AUD: &str = "freetube";

fn now() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
}

fn cfg(iss: &str, required: Option<(&str, &str)>) -> AuthConfig {
    AuthConfig {
        issuer: iss.into(),
        audience: AUD.into(),
        required_claim: required.map(|(k, v)| (k.into(), v.into())),
    }
}

fn claims(iss: &str) -> Value {
    json!({"iss": iss, "aud": AUD, "sub": "alice", "exp": now() + 600})
}

fn local(idp: &TestIdp, required: Option<(&str, &str)>) -> Verifier {
    Verifier::with_jwks(cfg(ISS, required), idp.jwks.clone())
}

fn with(mut c: Value, k: &str, v: Value) -> Value {
    c[k] = v;
    c
}

fn without(mut c: Value, k: &str) -> Value {
    c.as_object_mut().unwrap().remove(k);
    c
}

async fn assert_invalid(v: &Verifier, token: &str) {
    assert!(matches!(v.verify(token).await, Err(AuthError::Invalid)));
}

#[tokio::test]
async fn valid_token_yields_identity() {
    let idp = TestIdp::new();
    let id = local(&idp, None)
        .verify(&idp.token(claims(ISS)))
        .await
        .unwrap();
    assert_eq!((id.iss.as_str(), id.sub.as_str()), (ISS, "alice"));
}

#[tokio::test]
async fn audience_may_be_an_array() {
    let idp = TestIdp::new();
    let t = idp.token(with(claims(ISS), "aud", json!(["other", AUD])));
    assert!(local(&idp, None).verify(&t).await.is_ok());
}

#[tokio::test]
async fn wrong_issuer_audience_or_expired_is_invalid() {
    let idp = TestIdp::new();
    let v = local(&idp, None);
    for bad in [
        with(claims(ISS), "iss", json!("https://evil.example")),
        with(claims(ISS), "aud", json!("other")),
        with(claims(ISS), "aud", json!(["other"])),
        with(claims(ISS), "exp", json!(now() - 3600)),
        with(claims(ISS), "exp", json!(now() - 120)),
        with(claims(ISS), "nbf", json!(now() + 3600)),
        without(claims(ISS), "exp"),
        without(claims(ISS), "iss"),
        without(claims(ISS), "aud"),
        without(claims(ISS), "sub"),
        with(claims(ISS), "sub", json!(42)),
    ] {
        assert_invalid(&v, &idp.token(bad)).await;
    }
}

#[tokio::test]
async fn small_clock_skew_is_tolerated() {
    let idp = TestIdp::new();
    let v = local(&idp, None);
    let t = idp.token(with(claims(ISS), "exp", json!(now() - 30)));
    assert!(v.verify(&t).await.is_ok());
    let t = idp.token(with(claims(ISS), "nbf", json!(now() + 30)));
    assert!(v.verify(&t).await.is_ok());
}

#[tokio::test]
async fn hs256_none_garbage_and_forged_tokens_are_invalid() {
    let idp = TestIdp::new();
    let v = local(&idp, None);

    let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    h.kid = Some(common::KID.into());
    let key = jsonwebtoken::EncodingKey::from_secret(b"secret");
    let hs = jsonwebtoken::encode(&h, &claims(ISS), &key).unwrap();
    assert_invalid(&v, &hs).await;

    let none = format!(
        "{}.{}.",
        B64.encode(r#"{"alg":"none","kid":"test-key"}"#),
        B64.encode(claims(ISS).to_string())
    );
    assert_invalid(&v, &none).await;
    assert_invalid(&v, "not-a-jwt").await;
    assert_invalid(&v, "").await;

    // Same kid, different key.
    assert_invalid(&v, &TestIdp::new().token(claims(ISS))).await;
    // Unknown kid, and no refresh possible without a jwks_uri.
    assert_invalid(&v, &TestIdp::with_kid("other").token(claims(ISS))).await;
}

#[tokio::test]
async fn token_without_kid_is_invalid() {
    let idp = TestIdp::new();
    let t = idp.token(claims(ISS));
    let rest = t.split_once('.').unwrap().1;
    let bare = format!("{}.{rest}", B64.encode(r#"{"alg":"EdDSA"}"#));
    assert_invalid(&local(&idp, None), &bare).await;
}

#[tokio::test]
async fn required_claim_missing_is_forbidden_and_array_member_passes() {
    let idp = TestIdp::new();
    let v = local(&idp, Some(("groups", "freetube")));
    let tok = |c: Value| idp.token(with(claims(ISS), "groups", c));
    assert!(v.verify(&tok(json!(["family", "freetube"]))).await.is_ok());
    assert!(v.verify(&tok(json!("freetube"))).await.is_ok());
    for bad in [json!(["family"]), json!("family"), json!(7), json!(null)] {
        assert!(matches!(
            v.verify(&tok(bad)).await,
            Err(AuthError::Forbidden)
        ));
    }
    let t = idp.token(claims(ISS));
    assert!(matches!(v.verify(&t).await, Err(AuthError::Forbidden)));
}

#[tokio::test]
async fn forbidden_is_only_reported_for_authentic_tokens() {
    let idp = TestIdp::new();
    let v = local(&idp, Some(("groups", "freetube")));
    assert_invalid(&v, &TestIdp::new().token(claims(ISS))).await;
}

async fn discover(s: &Stub) -> Result<Verifier, AuthError> {
    Verifier::discover(cfg(&s.base, None), reqwest::Client::new()).await
}

#[tokio::test]
async fn discover_loads_the_jwks_and_verifies() {
    let idp = TestIdp::new();
    let s = stub(good_doc, &idp.jwks).await;
    let v = discover(&s).await.unwrap();
    assert!(v.verify(&idp.token(claims(&s.base))).await.is_ok());
    assert_eq!(s.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn discover_failures_are_jwks_errors() {
    let idp = TestIdp::new();
    let docs: [fn(&str) -> String; 5] = [
        |_| json!({"issuer": "https://other.example", "jwks_uri": "x"}).to_string(),
        |b| json!({"issuer": b}).to_string(),
        |_| "not json".into(),
        |b| json!({"issuer": b, "jwks_uri": format!("{b}/missing")}).to_string(),
        |b| {
            json!({"issuer": b, "jwks_uri": format!("{b}/.well-known/openid-configuration")})
                .to_string()
        },
    ];
    for doc in docs {
        let s = stub(doc, &idp.jwks).await;
        assert!(matches!(discover(&s).await, Err(AuthError::Jwks)));
    }
    // Unreachable issuer.
    let r = Verifier::discover(cfg("http://127.0.0.1:1", None), reqwest::Client::new()).await;
    assert!(matches!(r, Err(AuthError::Jwks)));
}

#[tokio::test]
async fn unknown_kid_refreshes_once_then_is_throttled() {
    let first = TestIdp::new();
    let s = stub(good_doc, &first.jwks).await;
    let v = discover(&s).await.unwrap();
    assert_eq!(s.hits.load(Ordering::SeqCst), 1);

    // A key rotation: the new key appears in the served JWKS after startup.
    let second = TestIdp::with_kid("rotated");
    let mut set = first.jwks.clone();
    set.keys.extend(second.jwks.keys.clone());
    *s.jwks.lock().unwrap() = serde_json::to_string(&set).unwrap();
    assert!(v.verify(&second.token(claims(&s.base))).await.is_ok());
    assert_eq!(s.hits.load(Ordering::SeqCst), 2);

    // Known kids never refetch; a new unknown kid within 60 s does not either.
    assert!(v.verify(&first.token(claims(&s.base))).await.is_ok());
    assert_invalid(&v, &TestIdp::with_kid("ghost").token(claims(&s.base))).await;
    assert_eq!(s.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn failed_refresh_reports_jwks_unavailable_then_throttles() {
    let idp = TestIdp::new();
    let s = stub(good_doc, &idp.jwks).await;
    let v = discover(&s).await.unwrap();
    *s.jwks.lock().unwrap() = "garbage".into();
    let t = TestIdp::with_kid("new").token(claims(&s.base));
    assert!(matches!(v.verify(&t).await, Err(AuthError::Jwks)));
    assert_invalid(&v, &t).await;
    assert_eq!(s.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn rs256_token_verifies_and_pinned_algorithm_is_enforced() {
    use jsonwebtoken::Algorithm;
    let idp = TestIdp::rsa();
    let v = local(&idp, None);
    assert!(v.verify(&idp.token(claims(ISS))).await.is_ok());
    // The JWK is labelled RS256: the same key must not verify RS512 or PS256 tokens.
    for alg in [Algorithm::RS512, Algorithm::PS256] {
        assert_invalid(&v, &idp.token_with_alg(alg, claims(ISS))).await;
    }
}

#[tokio::test]
async fn jwk_labelled_with_another_algorithm_is_rejected() {
    use jsonwebtoken::jwk::KeyAlgorithm;
    let mut idp = TestIdp::new();
    idp.jwks.keys[0].common.key_algorithm = Some(KeyAlgorithm::RS256);
    assert_invalid(&local(&idp, None), &idp.token(claims(ISS))).await;
    idp.jwks.keys[0].common.key_algorithm = None; // unpinned keys are fine
    assert!(
        local(&idp, None)
            .verify(&idp.token(claims(ISS)))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn keys_not_meant_for_signature_verification_are_rejected() {
    use jsonwebtoken::jwk::{KeyOperations, PublicKeyUse};
    let mut idp = TestIdp::new();
    let t = idp.token(claims(ISS));
    idp.jwks.keys[0].common.public_key_use = Some(PublicKeyUse::Encryption);
    assert_invalid(&local(&idp, None), &t).await;
    idp.jwks.keys[0].common.public_key_use = Some(PublicKeyUse::Signature);
    idp.jwks.keys[0].common.key_operations = Some(vec![KeyOperations::Encrypt]);
    assert_invalid(&local(&idp, None), &t).await;
    idp.jwks.keys[0].common.key_operations = Some(vec![KeyOperations::Verify]);
    assert!(local(&idp, None).verify(&t).await.is_ok());
}

#[tokio::test]
async fn refresh_is_retried_once_the_interval_has_elapsed() {
    let idp = TestIdp::new();
    let s = stub(good_doc, &idp.jwks).await;
    let v = discover(&s)
        .await
        .unwrap()
        .with_min_refresh_interval(std::time::Duration::ZERO);
    for expected in [2, 3] {
        assert_invalid(&v, &TestIdp::with_kid("ghost").token(claims(&s.base))).await;
        assert_eq!(s.hits.load(Ordering::SeqCst), expected);
    }
}

fn doc_with_issuer(issuer: &'static str) -> impl Fn(&str) -> String + Send + 'static {
    move |b| {
        let issuer = issuer.replace("{b}", b);
        json!({"issuer": issuer, "jwks_uri": format!("{b}/jwks")}).to_string()
    }
}

#[tokio::test]
async fn idp_issuer_with_trailing_slash_is_adopted_verbatim() {
    let idp = TestIdp::new();
    let s = stub(doc_with_issuer("{b}/"), &idp.jwks).await;
    let v = discover(&s).await.unwrap();
    let canonical = format!("{}/", s.base);
    assert_eq!(v.issuer(), canonical);
    let id = v.verify(&idp.token(claims(&canonical))).await.unwrap();
    assert_eq!(id.iss, canonical);
    assert_invalid(&v, &idp.token(claims(&s.base))).await;
}

#[tokio::test]
async fn configured_trailing_slash_is_dropped_for_the_idp_form() {
    let idp = TestIdp::new();
    let s = stub(doc_with_issuer("{b}"), &idp.jwks).await;
    let c = cfg(&format!("{}/", s.base), None);
    let v = Verifier::discover(c, reqwest::Client::new()).await.unwrap();
    assert_eq!(v.issuer(), s.base);
    assert!(v.verify(&idp.token(claims(&s.base))).await.is_ok());
    assert_invalid(&v, &idp.token(claims(&format!("{}/", s.base)))).await;
}

#[tokio::test]
async fn issuer_differing_beyond_one_trailing_slash_is_refused() {
    let idp = TestIdp::new();
    for doc in ["{b}/v2", "{b}//", "{b}/x/"] {
        let s = stub(doc_with_issuer(doc), &idp.jwks).await;
        assert!(matches!(discover(&s).await, Err(AuthError::Jwks)));
    }
}

#[tokio::test]
async fn discover_explains_why_it_failed_without_secrets() {
    let idp = TestIdp::new();
    let s = stub(doc_with_issuer("https://other.example"), &idp.jwks).await;
    let e = Verifier::discover_explained(cfg(&s.base, None), reqwest::Client::new())
        .await
        .err()
        .unwrap();
    assert!(
        e.contains("issuer") && e.contains("https://other.example"),
        "{e}"
    );
    let e = Verifier::discover_explained(cfg("http://127.0.0.1:1", None), reqwest::Client::new())
        .await
        .err()
        .unwrap();
    assert!(e.contains("127.0.0.1:1"), "{e}");
}

#[tokio::test(start_paused = true)]
async fn backoff_retries_with_doubling_delays_until_success() {
    use ftsync_server::auth::with_backoff;
    use std::time::Duration;
    let start = tokio::time::Instant::now();
    let mut calls = 0;
    let r = with_backoff(
        || {
            calls += 1;
            let n = calls;
            async move {
                if n < 3 {
                    Err(format!("down {n}"))
                } else {
                    Ok(n)
                }
            }
        },
        Duration::from_secs(2),
        6,
    )
    .await;
    assert_eq!(r, Ok(3));
    assert_eq!(start.elapsed(), Duration::from_secs(2 + 4));

    let start = tokio::time::Instant::now();
    let mut calls = 0;
    let r: Result<(), String> = with_backoff(
        || {
            calls += 1;
            let n = calls;
            async move { Err(format!("down {n}")) }
        },
        Duration::from_secs(2),
        2,
    )
    .await;
    assert_eq!(r, Err("down 3".into()));
    assert_eq!(start.elapsed(), Duration::from_secs(2 + 4));
}
