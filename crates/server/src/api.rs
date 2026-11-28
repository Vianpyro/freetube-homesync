//! HTTP API: validation, limits, authentication, access log.
//!
//! Neither logs nor error bodies ever carry request content, tokens or claims.

use std::error::Error as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{ConnectInfo, MatchedPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ftsync_core::api::{API_VERSION, PullResponse, PushRequest, PushResponse, ServerInfo};
use ftsync_core::{Change, Collection};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
use http_body_util::LengthLimitError;
use serde::Deserialize;
use serde_json::json;

use crate::auth::{AuthError, Verifier};
use crate::config::ServerConfig;
use crate::store::{Store, StoreError};

const MAX_CHANGES_PER_PUSH: usize = 5_000;
const MAX_DOC_BYTES: usize = 65_536;
const MAX_KEY_CHARS: usize = 256;
const DEFAULT_PULL_LIMIT: i64 = 1_000;
const MAX_PULL_LIMIT: i64 = 5_000;
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// Keyed limiters; `main` prunes them periodically.
pub struct Limits {
    pub ip: DefaultKeyedRateLimiter<IpAddr>,
    pub user: DefaultKeyedRateLimiter<i64>,
}

fn per_minute(n: u32) -> Quota {
    Quota::per_minute(NonZeroU32::new(n).unwrap_or(NonZeroU32::MIN))
}

#[derive(Clone)]
pub struct AppState {
    pub store: Arc<Store>,
    pub verifier: Arc<Verifier>,
    pub cfg: Arc<ServerConfig>,
    pub limits: Arc<Limits>,
}

impl AppState {
    pub fn new(store: Arc<Store>, verifier: Arc<Verifier>, cfg: Arc<ServerConfig>) -> Self {
        let limits = Limits {
            ip: RateLimiter::keyed(per_minute(cfg.rate_per_min_ip)),
            user: RateLimiter::keyed(per_minute(cfg.rate_per_min_user)),
        };
        Self {
            store,
            verifier,
            cfg,
            limits: Arc::new(limits),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ApiError {
    Invalid,
    Unauthorized,
    Forbidden,
    TooLarge,
    Timeout,
    RateLimited,
    Quota,
    IdpUnavailable,
    Internal,
}

impl ApiError {
    fn parts(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid_request"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "forbidden"),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            Self::Timeout => (StatusCode::REQUEST_TIMEOUT, "timeout"),
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Quota => (StatusCode::INSUFFICIENT_STORAGE, "quota_exceeded"),
            Self::IdpUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "idp_unavailable"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

fn json_error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code }))).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();
        let mut resp = json_error(status, code);
        if self == Self::Unauthorized {
            resp.headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        resp
    }
}

impl From<AuthError> for ApiError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::Invalid => Self::Unauthorized,
            AuthError::Forbidden => Self::Forbidden,
            AuthError::Jwks => Self::IdpUnavailable,
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::QuotaExceeded => Self::Quota,
            StoreError::Sqlite(e) => {
                tracing::error!(error = %e, "store failure");
                Self::Internal
            }
        }
    }
}

/// Runs a blocking store call off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, ApiError> {
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => Ok(result?),
        Err(_) => {
            tracing::error!("store task failed");
            Err(ApiError::Internal)
        }
    }
}

/// Set on responses so the access log can name the user.
#[derive(Clone, Copy)]
struct UserId(i64);

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/config", get(server_info))
        .route("/v1/changes", get(pull).post(push))
        .fallback(|| async { json_error(StatusCode::NOT_FOUND, "not_found") })
        .method_not_allowed_fallback(|| async {
            json_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed")
        })
        .layer(middleware::from_fn_with_state(state.clone(), ip_limit))
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

// ---- middleware ----

fn client_ip(req: &Request, header: Option<&str>) -> IpAddr {
    let from_header = header
        .and_then(|name| req.headers().get(name))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next()?.trim().parse().ok());
    let peer = || {
        req.extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip())
    };
    let ip = from_header
        .or_else(peer)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    bucket(ip)
}

/// IPv6 clients are limited per /64 (what one subscriber is handed), IPv4 per address.
fn bucket(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 64))),
        v4 => v4,
    }
}

async fn ip_limit(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let ip = client_ip(&req, s.cfg.real_ip_header.as_deref());
    if s.limits.ip.check_key(&ip).is_err() {
        return ApiError::RateLimited.into_response();
    }
    next.run(req).await
}

async fn access_log(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", |m| m.as_str())
        .to_owned();
    let start = Instant::now();
    let resp = next.run(req).await;
    let user_id = resp.extensions().get::<UserId>().map(|u| u.0);
    tracing::info!(
        %method,
        route,
        status = resp.status().as_u16(),
        duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        user_id,
        "request"
    );
    resp
}

// ---- authentication ----

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    let valid = scheme.eq_ignore_ascii_case("bearer")
        && !token.is_empty()
        && !token.contains(char::is_whitespace);
    valid.then_some(token)
}

/// Verifies the token and resolves the user.
async fn identify(s: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let token = bearer(headers).ok_or(ApiError::Unauthorized)?;
    let identity = s.verifier.verify(token).await?;
    let store = s.store.clone();
    let user = blocking(move || store.user(&identity.iss, &identity.sub)).await?;
    Ok(user)
}

fn limit_user(s: &AppState, user: i64) -> Result<(), ApiError> {
    s.limits
        .user
        .check_key(&user)
        .map_err(|_| ApiError::RateLimited)
}

// ---- validation ----

fn valid_key_part(s: &str) -> bool {
    (1..=MAX_KEY_CHARS).contains(&s.chars().count())
}

fn takes_parent(c: Collection) -> bool {
    matches!(c, Collection::PlaylistItems | Collection::Subscriptions)
}

fn valid_doc(doc: &Option<serde_json::Value>) -> bool {
    match doc {
        None => true,
        Some(d) => d.is_object() && serde_json::to_vec(d).is_ok_and(|v| v.len() <= MAX_DOC_BYTES),
    }
}

fn valid_change(c: &Change) -> bool {
    let key = &c.key;
    let parent_ok = match &key.parent {
        Some(p) => takes_parent(key.collection) && valid_key_part(p),
        None => !takes_parent(key.collection),
    };
    parent_ok && valid_key_part(&key.id) && valid_doc(&c.doc)
}

fn validate_push(req: &PushRequest) -> Result<(), ApiError> {
    if req.changes.len() > MAX_CHANGES_PER_PUSH {
        return Err(ApiError::TooLarge);
    }
    if req.changes.iter().all(valid_change) {
        Ok(())
    } else {
        Err(ApiError::Invalid)
    }
}

fn is_length_limit(e: &axum::Error) -> bool {
    let mut cur = e.source();
    while let Some(c) = cur {
        if c.is::<LengthLimitError>() {
            return true;
        }
        cur = c.source();
    }
    false
}

/// Reads at most `max` bytes, giving up after `BODY_TIMEOUT` (slow-drip clients).
async fn read_body(body: Body, max: usize) -> Result<Bytes, ApiError> {
    let read = tokio::time::timeout(BODY_TIMEOUT, to_bytes(body, max));
    match read.await {
        Err(_) => Err(ApiError::Timeout),
        Ok(Err(e)) if is_length_limit(&e) => Err(ApiError::TooLarge),
        Ok(r) => r.map_err(|_| ApiError::Invalid),
    }
}

fn parse_push(body: &[u8]) -> Result<PushRequest, ApiError> {
    let req: PushRequest = serde_json::from_slice(body).map_err(|_| ApiError::Invalid)?;
    validate_push(&req)?;
    Ok(req)
}

#[derive(Deserialize)]
struct PullQuery {
    since: Option<i64>,
    limit: Option<i64>,
}

fn page_params(q: Result<Query<PullQuery>, QueryRejection>) -> Result<(i64, usize), ApiError> {
    let Query(q) = q.map_err(|_| ApiError::Invalid)?;
    let since = q.since.unwrap_or(0);
    let limit = q.limit.unwrap_or(DEFAULT_PULL_LIMIT);
    if since < 0 || !(1..=MAX_PULL_LIMIT).contains(&limit) {
        return Err(ApiError::Invalid);
    }
    Ok((
        since,
        usize::try_from(limit).map_err(|_| ApiError::Invalid)?,
    ))
}

// ---- handlers ----

async fn server_info(State(s): State<AppState>) -> Json<ServerInfo> {
    Json(ServerInfo {
        issuer: s.verifier.issuer().to_owned(),
        client_id: s.cfg.client_id.clone(),
        api_version: API_VERSION,
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Answers `result` and attributes it to `user` in the access log, errors included.
fn reply<T: IntoResponse>(user: i64, result: Result<T, ApiError>) -> Response {
    let mut resp = result.into_response();
    resp.extensions_mut().insert(UserId(user));
    resp
}

async fn push(State(s): State<AppState>, req: Request) -> Response {
    // Authenticate before reading the body: anonymous clients must not make us buffer it.
    match identify(&s, req.headers()).await {
        Ok(user) => reply(user, push_for(&s, user, req.into_body()).await),
        Err(e) => e.into_response(),
    }
}

async fn push_for(s: &AppState, user: i64, body: Body) -> Result<Json<PushResponse>, ApiError> {
    limit_user(s, user)?;
    let bytes = read_body(body, s.cfg.max_body_bytes).await?;
    let changes = parse_push(&bytes)?.changes;
    let (store, quota, now) = (s.store.clone(), s.cfg.quota_entries, now_ms());
    let out = blocking(move || store.push(user, &changes, now, quota)).await?;
    Ok(Json(PushResponse {
        seq: out.seq,
        superseded: out.superseded,
    }))
}

async fn pull(
    State(s): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<PullQuery>, QueryRejection>,
) -> Response {
    match identify(&s, &headers).await {
        Ok(user) => reply(user, pull_for(&s, user, query).await),
        Err(e) => e.into_response(),
    }
}

async fn pull_for(
    s: &AppState,
    user: i64,
    query: Result<Query<PullQuery>, QueryRejection>,
) -> Result<Json<PullResponse>, ApiError> {
    limit_user(s, user)?;
    let (since, limit) = page_params(query)?;
    let store = s.store.clone();
    let page = blocking(move || store.pull(user, since, limit)).await?;
    Ok(Json(PullResponse {
        changes: page.changes,
        next: page.next,
        more: page.more,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_store_task_is_an_internal_error() {
        let r = blocking::<()>(|| panic!("boom")).await;
        assert_eq!(r, Err(ApiError::Internal));
    }
}
