//! OIDC login (authorization code + PKCE S256, loopback redirect) and the `TokenSource` built on it.
//!
//! Secrets never leave this module except as the bearer `token()` returns: `AuthError` carries
//! no token, code or provider error text, nothing here derives `Debug` over a token, and the
//! callback page is a fixed text.
use std::{
    collections::HashMap,
    future::IntoFuture,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ftsync_core::ServerInfo;
use rand::{RngCore, rngs::OsRng};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot},
};
use url::Url;

use crate::config::{https_or_loopback, without_trailing_slash};
use crate::server::{SyncError, TokenSource, http_client};

const KEYRING_SERVICE: &str = "freetube-homesync";
const SCOPE: &str = "openid offline_access";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// An access token with fewer seconds than this left is refreshed before use.
const MARGIN_SECS: u64 = 30;
/// A refresh token is used only this long after its `nbf`, in case our clock runs ahead.
const NBF_SKEW_SECS: f64 = 5.0;
const DEFAULT_LIFETIME: u64 = 300;
/// Caps a provider's `expires_in` so the expiry cannot overflow.
const MAX_LIFETIME: u64 = 24 * 60 * 60;
const SUCCESS_PAGE: &str = "Connecté, vous pouvez fermer cet onglet.";
const FAILURE_PAGE: &str = "Connexion refusée, retournez à l'application.";

#[derive(thiserror::Error, Debug)]
pub enum AuthError {
    /// Discovery document missing, malformed, for another issuer, or with a non-https endpoint.
    #[error("identity provider discovery failed")]
    Discovery,
    /// Network failure or timeout; the message may include a URL, never a token.
    #[error("identity provider unreachable: {0}")]
    Unreachable(String),
    /// The provider answered the authorization request with an error.
    #[error("login denied by the identity provider")]
    Denied,
    /// A callback arrived without our `state`: possibly forged, the login is abandoned.
    #[error("login callback did not match this login attempt")]
    StateMismatch,
    #[error("login timed out")]
    Timeout,
    /// The provider did not issue a refresh token (is `offline_access` allowed for this client?).
    #[error("identity provider issued no refresh token")]
    NoRefreshToken,
    #[error("not logged in")]
    NotLoggedIn,
    /// The token endpoint answered with this non-2xx status.
    #[error("token request rejected ({0})")]
    Rejected(u16),
    /// A 2xx from the token endpoint whose body does not parse.
    #[error("unexpected response from the identity provider")]
    Protocol,
    /// The secret store (OS keychain) failed; the message never contains the secret.
    #[error("secret store: {0}")]
    Store(String),
    /// The local callback server could not start.
    #[error("local callback server: {0}")]
    Callback(String),
    /// The fixed callback port could not be bound (taken by another program, or reserved).
    #[error("callback port {0} is already in use")]
    PortInUse(u16),
}

impl From<AuthError> for SyncError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Unreachable(m) => Self::Unreachable(m),
            // a locked keychain is transient: retry later rather than ask for a new login
            AuthError::Store(m) => Self::Unreachable(format!("secret store: {m}")),
            // OAuth errors (invalid_grant, invalid_client) are 400 or 401: log in again
            AuthError::Rejected(400 | 401) => Self::Unauthorized,
            // redirects, rate limits, timeouts, outages: the provider, not the login, is at fault
            AuthError::Rejected(code) => Self::Server(code),
            AuthError::Protocol => Self::Protocol,
            // no stored token
            _ => Self::Unauthorized,
        }
    }
}

/// The two secrets a login keeps between runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    Refresh,
    /// The access token and its expiry as JSON, so a new process does not refresh early.
    Access,
    /// Written and cleared before a login, to learn that the keychain works before the user
    /// goes through the browser.
    Probe,
}

/// Where the tokens live between runs.
pub trait SecretStore: Send + Sync {
    /// `Ok(None)` only when nothing is stored.
    ///
    /// # Errors
    /// `Store` when the backing store cannot be read (e.g. a locked keychain).
    fn get(&self, slot: Slot) -> Result<Option<String>, AuthError>;
    /// # Errors
    /// `Store` when the backing store refuses the write.
    fn set(&self, slot: Slot, v: &str) -> Result<(), AuthError>;
    /// Clearing an empty slot succeeds.
    ///
    /// # Errors
    /// `Store` when the backing store refuses the delete.
    fn clear(&self, slot: Slot) -> Result<(), AuthError>;
}

/// Forgets the login: both the refresh and the access token.
///
/// # Errors
/// `Store` when either cannot be deleted; the refresh token goes first.
pub fn logout(store: &impl SecretStore) -> Result<(), AuthError> {
    store.clear(Slot::Refresh)?;
    store.clear(Slot::Access)
}

/// The OS keychain (Keychain, Credential Manager, Secret Service), service `freetube-homesync`;
/// the refresh token is under `account`, the access token under `<account>#access`.
///
/// Thin pass-through to `keyring`, deliberately not exercised by the tests (they need a real
/// keychain or session bus); the tests use an in-memory `SecretStore`.
pub struct KeyringStore {
    pub account: String,
}

impl KeyringStore {
    fn entry(&self, slot: Slot) -> Result<keyring::Entry, AuthError> {
        keyring::Entry::new(KEYRING_SERVICE, &slot_account(&self.account, slot))
            .map_err(store_error)
    }
}

fn slot_account(account: &str, slot: Slot) -> String {
    match slot {
        Slot::Refresh => account.to_owned(),
        Slot::Access => format!("{account}#access"),
        Slot::Probe => format!("{account}#probe"),
    }
}

/// Whether `store` takes a secret, checked with `Slot::Probe`.
///
/// # Errors
/// `Store` when the write or the clear is refused (no keychain, a locked one).
pub fn check_store(store: &impl SecretStore) -> Result<(), AuthError> {
    store.set(Slot::Probe, "probe")?;
    store.clear(Slot::Probe)
}

fn store_error(e: keyring::Error) -> AuthError {
    AuthError::Store(e.to_string())
}

impl SecretStore for KeyringStore {
    fn get(&self, slot: Slot) -> Result<Option<String>, AuthError> {
        absent_ok(self.entry(slot)?.get_password())
    }
    fn set(&self, slot: Slot, v: &str) -> Result<(), AuthError> {
        self.entry(slot)?.set_password(v).map_err(store_error)
    }
    fn clear(&self, slot: Slot) -> Result<(), AuthError> {
        absent_ok(self.entry(slot)?.delete_credential()).map(drop)
    }
}

/// A missing entry is `None`, not an error: nothing stored reads as logged out and clearing
/// twice succeeds. Any other keychain failure stays an error.
fn absent_ok<T>(r: keyring::Result<T>) -> Result<Option<T>, AuthError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(store_error(e)),
    }
}

struct Endpoints {
    authorization: Url,
    token: Url,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

/// https, or http on the loopback host (local test providers).
fn secure(raw: &str) -> Result<Url, AuthError> {
    https_or_loopback(raw).ok_or(AuthError::Discovery)
}

fn endpoints(doc: &Discovery, issuer: &str) -> Result<Endpoints, AuthError> {
    if without_trailing_slash(&doc.issuer) != without_trailing_slash(issuer) {
        return Err(AuthError::Discovery);
    }
    Ok(Endpoints {
        authorization: secure(&doc.authorization_endpoint)?,
        token: secure(&doc.token_endpoint)?,
    })
}

fn unreachable(e: reqwest::Error) -> AuthError {
    AuthError::Unreachable(e.to_string())
}

async fn discover(http: &Client, issuer: &str) -> Result<Endpoints, AuthError> {
    let base = without_trailing_slash(issuer);
    secure(base)?;
    let resp = http
        .get(format!("{base}/.well-known/openid-configuration"))
        .send()
        .await
        .map_err(unreachable)?;
    if !resp.status().is_success() {
        return Err(AuthError::Discovery);
    }
    let doc: Discovery = resp.json().await.map_err(|_| AuthError::Discovery)?;
    endpoints(&doc, issuer)
}

fn random(n: usize) -> String {
    let mut bytes = vec![0; n];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The per-login secrets: the PKCE verifier and the `state` the callback must echo.
struct Attempt {
    verifier: String,
    state: String,
    redirect_uri: String,
}

impl Attempt {
    fn new(port: u16) -> Self {
        Self {
            verifier: random(64),
            state: random(32),
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
        }
    }

    fn authorize_url(&self, endpoint: &Url, client_id: &str) -> Url {
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(self.verifier.as_bytes()));
        let mut url = endpoint.clone();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", &self.redirect_uri)
            .append_pair("scope", SCOPE)
            .append_pair("state", &self.state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256");
        url
    }
}

type Outcome = Result<String, AuthError>;

struct Callback {
    state: String,
    tx: mpsc::Sender<Outcome>,
}

/// The authorization code, if the callback carries our `state`. An `error=` response has no
/// `code`, so it is `Denied`; its description is never read.
fn outcome(state: &str, q: &HashMap<String, String>) -> Outcome {
    if q.get("state").map(String::as_str) != Some(state) {
        return Err(AuthError::StateMismatch);
    }
    q.get("code").cloned().ok_or(AuthError::Denied)
}

async fn callback(
    State(cb): State<Arc<Callback>>,
    Query(q): Query<HashMap<String, String>>,
) -> (StatusCode, &'static str) {
    let result = outcome(&cb.state, &q);
    let page = match result {
        Ok(_) => (StatusCode::OK, SUCCESS_PAGE),
        Err(_) => (StatusCode::BAD_REQUEST, FAILURE_PAGE),
    };
    // only the first callback counts; the login stops listening after it
    let _ = cb.tx.try_send(result);
    page
}

/// Serves `GET /callback` until one arrives or the login times out, then shuts the server down.
async fn wait_for_code(listener: TcpListener, state: String, open: impl FnOnce()) -> Outcome {
    let (tx, mut rx) = mpsc::channel(1);
    let (_stop, stopped) = oneshot::channel::<()>();
    let app = Router::new()
        .route("/callback", get(callback))
        .method_not_allowed_fallback(async || StatusCode::NOT_FOUND)
        .with_state(Arc::new(Callback { state, tx }));
    let serve = axum::serve(listener, app).with_graceful_shutdown(async {
        let _ = stopped.await;
    });
    tokio::spawn(serve.into_future());
    open();
    tokio::time::timeout(LOGIN_TIMEOUT, rx.recv())
        .await
        .ok()
        .flatten()
        .unwrap_or(Err(AuthError::Timeout))
}

/// The RFC 6749 §5.2 error body; `error_description` is free text and never read.
#[derive(Deserialize, Default)]
struct OAuthError {
    #[serde(default)]
    error: String,
}

/// The `error` code if it looks like one (`[A-Za-z_ ]{1,40}`: Rauthy uses capitalized words),
/// so a hostile body cannot inject text into the log.
fn loggable(code: &str) -> &str {
    let plain = (1..=40).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'_' || b == b' ');
    if plain { code } else { "unknown" }
}

/// Logs the provider's error code (the only diagnostic it gives) and keeps it out of the error.
async fn refused(resp: reqwest::Response) -> AuthError {
    let status = resp.status().as_u16();
    let body: OAuthError = resp.json().await.unwrap_or_default();
    tracing::warn!(
        status,
        error = loggable(&body.error),
        "token endpoint refused the request"
    );
    AuthError::Rejected(status)
}

/// Never `Debug`: it holds tokens.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

/// The access token, in memory and as JSON in `Slot::Access`. Never `Debug`.
#[derive(Serialize, Deserialize)]
struct Access {
    token: String,
    /// Expiry in Unix seconds: wall clock, since it is read by later processes.
    exp: u64,
}

fn unix_now() -> u64 {
    UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs())
}

/// At least `MARGIN_SECS` left at `now`.
fn fresh(exp: u64, now: u64) -> bool {
    exp.saturating_sub(now) >= MARGIN_SECS
}

/// The cached token while it is fresh.
fn usable(cached: Option<&Access>) -> Option<String> {
    cached
        .filter(|a| fresh(a.exp, unix_now()))
        .map(|a| a.token.clone())
}

/// The access token in `Slot::Access`. Best effort: an unreadable or corrupt one only costs a
/// refresh.
fn saved_access(store: &impl SecretStore) -> Option<Access> {
    let json = store.get(Slot::Access).ok()??;
    serde_json::from_str(&json).ok()
}

#[derive(Deserialize)]
struct Claims {
    nbf: Option<f64>,
}

/// The `nbf` of a JWT refresh token (payload only, no signature check: it is a hint about when
/// the provider will accept it). Opaque tokens have none.
fn nbf(token: &str) -> Option<f64> {
    let parts: Vec<&str> = token.split('.').collect();
    let [_, payload, _] = parts.as_slice() else {
        return None;
    };
    let json = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice::<Claims>(&json).ok()?.nbf
}

/// Using a refresh token before its `nbf` makes providers like Rauthy revoke the whole session,
/// so wait until `nbf` plus some skew has passed.
///
/// `nbf` is the provider's clock, `now` ours. Ours behind only delays the refresh (a transient
/// error until it catches up); ours more than `NBF_SKEW_SECS` ahead lets the refresh go early
/// and the provider revokes the session: the user must log in again. Keep the clock synced.
#[allow(clippy::cast_precision_loss)] // Unix seconds fit an f64 exactly for millions of years
fn too_early(token: &str, now: u64) -> bool {
    nbf(token).is_some_and(|nbf| (now as f64) < nbf + NBF_SKEW_SECS)
}

/// Bearer tokens for the sync server, refreshed from the refresh token in `S`.
pub struct OidcTokens<S: SecretStore> {
    client_id: String,
    token_endpoint: Url,
    http: Client,
    store: S,
    /// Locked across a refresh so concurrent callers wait for one rotation instead of racing.
    cached: Mutex<Option<Access>>,
}

impl<S: SecretStore> OidcTokens<S> {
    /// Logs in through the browser: `open(url)` should show `url` to the user; when it returns
    /// false the login still waits (the caller prints the URL instead).
    ///
    /// The callback listens on `127.0.0.1:<port>`, so `http://127.0.0.1:<port>/callback` must be
    /// a registered redirect URI (providers like Rauthy accept no port wildcard). `port` 0 picks
    /// a free port, for providers that allow any loopback port (RFC 8252).
    ///
    /// # Errors
    /// `PortInUse` when `port` cannot be bound; any other `AuthError`. Nothing is stored unless
    /// the whole flow succeeds.
    pub async fn login(
        info: &ServerInfo,
        store: S,
        port: u16,
        open: impl Fn(&str) -> bool,
    ) -> Result<Self, AuthError> {
        let (tokens, authorization) = Self::connect(info, store).await?;
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|_| AuthError::PortInUse(port))?;
        let port = listener
            .local_addr()
            .map_err(|e| AuthError::Callback(e.to_string()))?
            .port();
        let attempt = Attempt::new(port);
        let url = attempt.authorize_url(&authorization, &tokens.client_id);
        let code = wait_for_code(listener, attempt.state.clone(), || {
            open(url.as_str());
        })
        .await?;
        let resp = tokens
            .exchange(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &attempt.redirect_uri),
                ("client_id", &tokens.client_id),
                ("code_verifier", &attempt.verifier),
            ])
            .await?;
        if resp.refresh_token.is_none() {
            return Err(AuthError::NoRefreshToken);
        }
        let access = tokens.keep(resp)?;
        *tokens.cached.lock().await = Some(access);
        Ok(tokens)
    }

    /// Picks up a previous login from the keychain: the saved access token while it lasts, then
    /// the refresh token.
    ///
    /// # Errors
    /// `NotLoggedIn` when no refresh token is stored, `Store`, else discovery errors.
    pub async fn resume(info: &ServerInfo, store: S) -> Result<Self, AuthError> {
        if store.get(Slot::Refresh)?.is_none() {
            return Err(AuthError::NotLoggedIn);
        }
        let access = saved_access(&store);
        let tokens = Self::connect(info, store).await?.0;
        *tokens.cached.lock().await = access;
        Ok(tokens)
    }

    async fn connect(info: &ServerInfo, store: S) -> Result<(Self, Url), AuthError> {
        let http = http_client(Duration::from_secs(30))
            .map_err(|_| AuthError::Unreachable("cannot build HTTP client".into()))?;
        let ep = discover(&http, &info.issuer).await?;
        let tokens = Self {
            client_id: info.client_id.clone(),
            token_endpoint: ep.token,
            http,
            store,
            cached: Mutex::new(None),
        };
        Ok((tokens, ep.authorization))
    }

    async fn exchange(&self, form: &[(&str, &str)]) -> Result<TokenResponse, AuthError> {
        let resp = self
            .http
            .post(self.token_endpoint.clone())
            .form(form)
            .send()
            .await
            .map_err(unreachable)?;
        if !resp.status().is_success() {
            return Err(refused(resp).await);
        }
        resp.json().await.map_err(|_| AuthError::Protocol)
    }

    /// Stores a rotated refresh token and the new access token, and returns the latter. Only
    /// the refresh token must be stored; a refused access token (too large for the Windows
    /// Credential Manager, say) stays in memory and costs the next process a refresh.
    fn keep(&self, resp: TokenResponse) -> Result<Access, AuthError> {
        if let Some(rotated) = &resp.refresh_token {
            self.store.set(Slot::Refresh, rotated)?;
        }
        let lifetime = resp
            .expires_in
            .unwrap_or(DEFAULT_LIFETIME)
            .min(MAX_LIFETIME);
        let access = Access {
            token: resp.access_token,
            exp: unix_now() + lifetime,
        };
        let json = serde_json::to_string(&access).map_err(|_| AuthError::Protocol)?;
        if let Err(e) = self.store.set(Slot::Access, &json) {
            tracing::warn!("access token kept in memory only: {e}");
        }
        Ok(access)
    }

    /// Another process may have renewed already: its fresh access token is adopted, which also
    /// spares a refresh token that rotation has made stale for us.
    async fn renew(&self, cached: &mut Option<Access>) -> Result<String, SyncError> {
        let saved = saved_access(&self.store);
        if let Some(token) = usable(saved.as_ref()) {
            *cached = saved;
            return Ok(token);
        }
        let refresh = self
            .store
            .get(Slot::Refresh)?
            .ok_or(AuthError::NotLoggedIn)?;
        if too_early(&refresh, unix_now()) {
            return Err(SyncError::Unreachable("refresh token not yet valid".into()));
        }
        let resp = self
            .exchange(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh),
                ("client_id", &self.client_id),
            ])
            .await?;
        let access = self.keep(resp)?;
        let token = access.token.clone();
        *cached = Some(access);
        Ok(token)
    }
}

impl<S: SecretStore> TokenSource for OidcTokens<S> {
    async fn token(&self) -> Result<String, SyncError> {
        let mut cached = self.cached.lock().await;
        if let Some(token) = usable(cached.as_ref()) {
            return Ok(token);
        }
        self.renew(&mut cached).await
    }

    /// After a 401. A token still fresh by our clock was refused anyway (clock skew, revoked
    /// session): forget it and report a transient error, so the next `token()` renews behind
    /// the `nbf` gate, instead of spending the refresh token now. A truly revoked session then
    /// fails the renewal and asks for a new login.
    async fn refresh(&self) -> Result<String, SyncError> {
        let mut cached = self.cached.lock().await;
        if usable(cached.as_ref()).is_some() {
            *cached = None;
            self.store.clear(Slot::Access)?;
            return Err(SyncError::Unreachable(
                "access token refused, retrying".into(),
            ));
        }
        self.renew(&mut cached).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freshness_needs_30_seconds() {
        assert!(fresh(130, 100));
        assert!(fresh(1_000, 100));
        assert!(!fresh(129, 100));
        assert!(!fresh(50, 100));
    }

    fn jwt(payload: &str) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(payload))
    }

    #[test]
    fn refresh_token_waits_for_nbf_plus_skew() {
        let t = jwt(r#"{"nbf":100}"#);
        assert!(too_early(&t, 104));
        assert!(!too_early(&t, 105));
        assert!(!too_early(&t, 1_000));
        assert!(too_early(&jwt(r#"{"nbf":100.5}"#), 105));
    }

    #[test]
    fn tokens_without_a_readable_nbf_are_never_early() {
        for t in [
            "opaque-token".to_owned(),
            jwt(r#"{"sub":"x"}"#),
            jwt(r#"{"nbf":"soon"}"#),
            jwt("not json"),
            "a.!!!.c".to_owned(),
            format!("{}.extra", jwt(r#"{"nbf":100}"#)),
            "a.b".to_owned(),
        ] {
            assert!(!too_early(&t, 0), "{t}");
        }
    }

    #[test]
    fn access_token_has_its_own_keychain_account() {
        assert_eq!(slot_account("https://s", Slot::Refresh), "https://s");
        assert_eq!(slot_account("https://s", Slot::Access), "https://s#access");
        assert_eq!(slot_account("https://s", Slot::Probe), "https://s#probe");
    }

    #[test]
    fn only_a_plain_oauth_error_code_is_logged() {
        for ok in [
            "invalid_grant",
            "Invalid_grant",
            "Invalid Grant",
            "a",
            &"x".repeat(40),
        ] {
            assert_eq!(loggable(ok), ok);
        }
        for bad in [
            "",
            &"x".repeat(41),
            "<script>",
            "invalid-grant",
            "grant1",
            "grant\n",
        ] {
            assert_eq!(loggable(bad), "unknown", "{bad:?}");
        }
    }

    #[test]
    fn only_a_missing_entry_reads_as_absent() {
        assert!(matches!(absent_ok(Ok(7)), Ok(Some(7))));
        assert!(matches!(
            absent_ok::<()>(Err(keyring::Error::NoEntry)),
            Ok(None)
        ));
        let failure = keyring::Error::Invalid("user".into(), "empty".into());
        assert!(matches!(
            absent_ok::<()>(Err(failure)),
            Err(AuthError::Store(_))
        ));
    }
}
