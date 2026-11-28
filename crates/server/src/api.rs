//! HTTP API: validation, limits, authentication, access log.
//!
//! Neither logs nor error bodies ever carry request content, tokens or claims.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, QueryRejection};
use axum::extract::{ConnectInfo, DefaultBodyLimit, MatchedPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use ftsync_core::api::{API_VERSION, PullResponse, PushRequest, PushResponse, ServerInfo};
use ftsync_core::{Change, Collection};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};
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
            Self::RateLimited => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Quota => (StatusCode::INSUFFICIENT_STORAGE, "quota_exceeded"),
            Self::IdpUnavailable => (StatusCode::SERVICE_UNAVAILABLE, "idp_unavailable"),
            Self::Internal => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.parts();
        let mut resp = (status, Json(json!({ "error": code }))).into_response();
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
            StoreError::Sqlite(_) => {
                tracing::error!("store failure");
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
        .layer(DefaultBodyLimit::max(state.cfg.max_body_bytes))
        .layer(middleware::from_fn_with_state(state.clone(), ip_limit))
        .layer(middleware::from_fn(access_log))
        .with_state(state)
}

// ---- middleware ----

fn client_ip(req: &Request, header: Option<&str>) -> IpAddr {
    let from_header = header
        .and_then(|name| req.headers().get(name))
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    let peer = || {
        req.extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip())
    };
    from_header
        .or_else(peer)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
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

/// Verifies the token, resolves the user and applies the per-user limit.
async fn authenticate(s: &AppState, headers: &HeaderMap) -> Result<i64, ApiError> {
    let token = bearer(headers).ok_or(ApiError::Unauthorized)?;
    let identity = s.verifier.verify(token).await?;
    let store = s.store.clone();
    let user = blocking(move || store.user(&identity.iss, &identity.sub)).await?;
    s.limits
        .user
        .check_key(&user)
        .map_err(|_| ApiError::RateLimited)?;
    Ok(user)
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

fn body_error(r: BytesRejection) -> ApiError {
    if r.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ApiError::TooLarge
    } else {
        ApiError::Invalid
    }
}

fn parse_push(body: Result<Bytes, BytesRejection>) -> Result<PushRequest, ApiError> {
    let req: PushRequest =
        serde_json::from_slice(&body.map_err(body_error)?).map_err(|_| ApiError::Invalid)?;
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
        issuer: s.cfg.issuer.clone(),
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

async fn push(
    State(s): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<(Extension<UserId>, Json<PushResponse>), ApiError> {
    let user = authenticate(&s, &headers).await?;
    let changes = parse_push(body)?.changes;
    let (store, quota, now) = (s.store.clone(), s.cfg.quota_entries, now_ms());
    let out = blocking(move || store.push(user, &changes, now, quota)).await?;
    let resp = PushResponse {
        seq: out.seq,
        superseded: out.superseded,
    };
    Ok((Extension(UserId(user)), Json(resp)))
}

async fn pull(
    State(s): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<PullQuery>, QueryRejection>,
) -> Result<(Extension<UserId>, Json<PullResponse>), ApiError> {
    let user = authenticate(&s, &headers).await?;
    let (since, limit) = page_params(query)?;
    let store = s.store.clone();
    let page = blocking(move || store.pull(user, since, limit)).await?;
    let resp = PullResponse {
        changes: page.changes,
        next: page.next,
        more: page.more,
    };
    Ok((Extension(UserId(user)), Json(resp)))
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
