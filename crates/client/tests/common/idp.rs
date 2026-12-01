//! A mini OIDC identity provider on 127.0.0.1 and an in-memory secret store.
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Form, Json, Router,
    extract::{Query, State},
    http::{StatusCode, header::LOCATION},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ftsync_client::auth::{AuthError, OidcTokens, SecretStore, Slot};
use ftsync_core::ServerInfo;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;
use url::Url;

pub const CLIENT_ID: &str = "ftsync";
pub const SUCCESS_PAGE: &str = "Connecté, vous pouvez fermer cet onglet.";

/// In-memory secret store (shared by clones, like the keychain between processes); `broken`
/// makes reads fail like a locked keychain.
#[derive(Clone, Default)]
pub struct Mem {
    pub slots: Arc<Mutex<HashMap<Slot, String>>>,
    pub broken: Arc<AtomicBool>,
    /// Writes to `Slot::Access` fail, like a token too large for the Windows Credential Manager.
    pub refuse_access: Arc<AtomicBool>,
    /// Every write fails, like a session without a usable keychain.
    pub read_only: Arc<AtomicBool>,
}

impl Mem {
    pub fn with(refresh: &str) -> Self {
        let m = Self::default();
        m.slots
            .lock()
            .unwrap()
            .insert(Slot::Refresh, refresh.into());
        m
    }
    /// The stored refresh token.
    pub fn value(&self) -> Option<String> {
        self.slot(Slot::Refresh)
    }
    pub fn slot(&self, slot: Slot) -> Option<String> {
        self.slots.lock().unwrap().get(&slot).cloned()
    }
}

impl SecretStore for Mem {
    fn get(&self, slot: Slot) -> Result<Option<String>, AuthError> {
        if self.broken.load(Ordering::SeqCst) {
            return Err(AuthError::Store("locked".into()));
        }
        Ok(self.slot(slot))
    }
    fn set(&self, slot: Slot, v: &str) -> Result<(), AuthError> {
        if self.read_only.load(Ordering::SeqCst) {
            return Err(AuthError::Store("no keychain".into()));
        }
        if slot == Slot::Access && self.refuse_access.load(Ordering::SeqCst) {
            return Err(AuthError::Store("too large".into()));
        }
        self.slots.lock().unwrap().insert(slot, v.into());
        Ok(())
    }
    fn clear(&self, slot: Slot) -> Result<(), AuthError> {
        self.slots.lock().unwrap().remove(&slot);
        Ok(())
    }
}

pub fn unix_now() -> i64 {
    let since = std::time::UNIX_EPOCH.elapsed().unwrap();
    i64::try_from(since.as_secs()).unwrap()
}

/// What the mini-IdP does differently from a well-behaved provider.
#[derive(Default)]
pub struct Knobs {
    pub issuer: Option<String>,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub tamper_state: bool,
    pub deny: bool,
    pub no_refresh: bool,
    pub expires_in: Option<u64>,
    pub token_status: Option<u16>,
    /// Body sent with `token_status` (default `{}`).
    pub token_body: Option<&'static str>,
    /// Discovery answers 302 to this URL.
    pub discovery_redirect: Option<String>,
    /// The token endpoint answers 307 (method and body kept) to this URL.
    pub token_redirect: Option<String>,
    /// Refresh tokens are JWTs whose `nbf` is this many seconds after issuance; like Rauthy,
    /// using one before `nbf` revokes it (401).
    pub nbf_in: Option<i64>,
}

#[derive(Default)]
pub struct Idp {
    pub base: Mutex<String>,
    pub knobs: Mutex<Knobs>,
    /// code -> (code_challenge, redirect_uri)
    pub codes: Mutex<HashMap<String, (String, String)>>,
    /// The one refresh token currently valid (rotated on every use).
    pub refresh: Mutex<String>,
    pub issued: Mutex<usize>,
    pub grants: Mutex<Vec<String>>,
    pub authorize_queries: Mutex<Vec<HashMap<String, String>>>,
    /// (code_challenge, code_verifier) of every accepted code exchange.
    pub pkce: Mutex<Vec<(String, String)>>,
}

impl Idp {
    pub fn knob(&self, f: impl FnOnce(&mut Knobs)) {
        f(&mut self.knobs.lock().unwrap());
    }
    pub fn valid_refresh(&self) -> String {
        self.refresh.lock().unwrap().clone()
    }
    pub fn grants(&self) -> Vec<String> {
        self.grants.lock().unwrap().clone()
    }
}

pub fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub async fn discovery(State(idp): State<Arc<Idp>>) -> Response {
    let base = idp.base.lock().unwrap().clone();
    let k = idp.knobs.lock().unwrap();
    if let Some(to) = &k.discovery_redirect {
        return (StatusCode::FOUND, [(LOCATION, to.clone())]).into_response();
    }
    Json(json!({
        "issuer": k.issuer.clone().unwrap_or_else(|| base.clone()),
        "authorization_endpoint": k.authorization_endpoint.clone().unwrap_or_else(|| format!("{base}/authorize")),
        "token_endpoint": k.token_endpoint.clone().unwrap_or_else(|| format!("{base}/token")),
    }))
    .into_response()
}

pub async fn authorize(
    State(idp): State<Arc<Idp>>,
    Query(q): Query<HashMap<String, String>>,
) -> Redirect {
    idp.authorize_queries.lock().unwrap().push(q.clone());
    let k = idp.knobs.lock().unwrap();
    let state = if k.tamper_state {
        "forged"
    } else {
        &q["state"]
    };
    let mut to = Url::parse(&q["redirect_uri"]).unwrap();
    if k.deny {
        to.query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("error_description", "provider secret detail")
            .append_pair("state", state);
    } else {
        let code = format!("code-{}", idp.codes.lock().unwrap().len() + 1);
        idp.codes.lock().unwrap().insert(
            code.clone(),
            (q["code_challenge"].clone(), q["redirect_uri"].clone()),
        );
        to.query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", state);
    }
    Redirect::to(to.as_str())
}

pub fn b64_json(v: &serde_json::Value) -> String {
    URL_SAFE_NO_PAD.encode(v.to_string())
}

pub fn refresh_token_for(n: usize, nbf_in: Option<i64>) -> String {
    match nbf_in {
        None => format!("rt-{n}"),
        Some(d) => format!(
            "{}.{}.rt-{n}",
            b64_json(&json!({"alg": "EdDSA"})),
            b64_json(&json!({"nbf": unix_now() + d, "jti": n}))
        ),
    }
}

pub fn used_too_early(token: &str) -> bool {
    let Some(payload) = token.split('.').nth(1) else {
        return false;
    };
    let claims: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
    claims["nbf"].as_i64().unwrap() > unix_now()
}

pub fn invalid_grant() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "invalid_grant", "error_description": "provider secret detail"})),
    )
        .into_response()
}

pub fn code_ok(idp: &Idp, f: &HashMap<String, String>) -> bool {
    let Some((challenge, redirect)) = idp.codes.lock().unwrap().remove(&f["code"]) else {
        return false;
    };
    let verifier = &f["code_verifier"];
    idp.pkce
        .lock()
        .unwrap()
        .push((challenge.clone(), verifier.clone()));
    s256(verifier) == challenge && f["redirect_uri"] == redirect && f["client_id"] == CLIENT_ID
}

pub async fn token(
    State(idp): State<Arc<Idp>>,
    Form(f): Form<HashMap<String, String>>,
) -> Response {
    idp.grants.lock().unwrap().push(f["grant_type"].clone());
    if let Some(to) = &idp.knobs.lock().unwrap().token_redirect {
        return (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, to.clone())]).into_response();
    }
    let k = idp.knobs.lock().unwrap();
    if let Some(s) = k.token_status {
        let body = k.token_body.unwrap_or("{}");
        return (StatusCode::from_u16(s).unwrap(), body).into_response();
    }
    drop(k);
    let ok = match f["grant_type"].as_str() {
        "authorization_code" => code_ok(&idp, &f),
        "refresh_token" if used_too_early(&f["refresh_token"]) => {
            *idp.refresh.lock().unwrap() = "revoked".into();
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        "refresh_token" => {
            f["refresh_token"] == *idp.refresh.lock().unwrap() && f["client_id"] == CLIENT_ID
        }
        _ => false,
    };
    if !ok {
        return invalid_grant();
    }
    let n = {
        let mut issued = idp.issued.lock().unwrap();
        *issued += 1;
        *issued
    };
    let k = idp.knobs.lock().unwrap();
    let refresh = refresh_token_for(n, k.nbf_in);
    *idp.refresh.lock().unwrap() = refresh.clone();
    let mut body = json!({"access_token": format!("at-{n}"), "token_type": "Bearer"});
    if !k.no_refresh {
        body["refresh_token"] = json!(refresh);
    }
    if let Some(e) = k.expires_in {
        body["expires_in"] = json!(e);
    }
    Json(body).into_response()
}

pub async fn idp() -> (Arc<Idp>, ServerInfo) {
    let idp = Arc::new(Idp::default());
    *idp.refresh.lock().unwrap() = "rt-0".into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    *idp.base.lock().unwrap() = base.clone();
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/authorize", get(authorize))
        .route("/token", post(token))
        .with_state(idp.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let info =
        serde_json::from_value(json!({"issuer": base, "client_id": CLIENT_ID, "api_version": 1}))
            .unwrap();
    (idp, info)
}

pub type Page = Arc<Mutex<Option<JoinHandle<(u16, String)>>>>;

/// A browser that follows the redirect chain of the URL it is given; the last page lands in `page`.
pub fn browser(page: &Page) -> impl Fn(&str) -> bool + use<> {
    let page = page.clone();
    move |url: &str| {
        let url = url.to_owned();
        *page.lock().unwrap() = Some(tokio::spawn(async move {
            let r = reqwest::get(url).await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }));
        true
    }
}

pub async fn landed(page: &Page) -> (u16, String) {
    let handle = page.lock().unwrap().take().unwrap();
    handle.await.unwrap()
}

pub async fn resumed(idp: &Idp, info: &ServerInfo) -> (OidcTokens<Mem>, Mem) {
    let store = Mem::with(&idp.valid_refresh());
    (
        OidcTokens::resume(info, store.clone()).await.unwrap(),
        store,
    )
}
