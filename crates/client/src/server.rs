//! Client side of the server API: the trait the engine syncs through and its HTTP implementation.
use std::{future::Future, time::Duration};

use ftsync_core::{
    api::{PullResponse, PushRequest, PushResponse, ServerInfo},
    merge::Change,
};
use reqwest::{Client, RequestBuilder, StatusCode, redirect::Policy};
use serde::de::DeserializeOwned;

use crate::config::without_trailing_slash;

/// No variant carries a response body.
#[derive(thiserror::Error, Debug)]
pub enum SyncError {
    /// Network failure or timeout; the message may include the URL, never a token.
    #[error("server unreachable: {0}")]
    Unreachable(String),
    /// 401 even after a token refresh: the user must log in again.
    #[error("not authorized, log in again")]
    Unauthorized,
    /// 403: this account is not allowed on this server.
    #[error("account not allowed on this server")]
    Forbidden,
    /// 409: our cursor is ahead of the server's.
    #[error("cursor ahead of the server")]
    CursorAhead,
    #[error("rate limited")]
    RateLimited,
    /// Any other 4xx (400, 413, 507, ...); 408 is `Unreachable`.
    #[error("request rejected ({0})")]
    Rejected(u16),
    /// 5xx, including 503 when the identity provider is down.
    #[error("server error ({0})")]
    Server(u16),
    /// A 2xx whose body does not parse.
    #[error("unexpected response from the server")]
    Protocol,
}

pub trait SyncServer {
    fn info(&self) -> impl Future<Output = Result<ServerInfo, SyncError>> + Send;
    fn push(
        &self,
        changes: &[Change],
    ) -> impl Future<Output = Result<PushResponse, SyncError>> + Send;
    fn pull(
        &self,
        since: i64,
        limit: usize,
    ) -> impl Future<Output = Result<PullResponse, SyncError>> + Send;
}

pub trait TokenSource: Sync {
    fn token(&self) -> impl Future<Output = Result<String, SyncError>> + Send;
    /// Gets a fresh token after the server refused the current one.
    fn refresh(&self) -> impl Future<Output = Result<String, SyncError>> + Send;
}

pub struct HttpServer<T: TokenSource> {
    pub base_url: String,
    pub tokens: T,
    http: Client,
}

impl<T: TokenSource> HttpServer<T> {
    /// # Errors
    /// `Unreachable` when the HTTP client cannot be built (TLS backend failure).
    pub fn new(base_url: &str, tokens: T) -> Result<Self, SyncError> {
        let http = http_client(Duration::from_secs(60))
            .map_err(|_| SyncError::Unreachable("cannot build HTTP client".into()))?;
        Ok(Self {
            base_url: without_trailing_slash(base_url).to_owned(),
            tokens,
            http,
        })
    }

    /// Sends the request built by `build(token)`; on 401 refreshes the token and retries once.
    async fn authed<R: DeserializeOwned>(
        &self,
        build: impl Fn(&str) -> RequestBuilder + Sync,
    ) -> Result<R, SyncError> {
        let token = self.tokens.token().await?;
        match send(build(&token)).await {
            Err(SyncError::Unauthorized) => send(build(&self.tokens.refresh().await?)).await,
            other => other,
        }
    }
}

/// The client every outgoing request uses: 5 s to connect, and no redirects. A followed 307/308
/// would resend the body (changes, an authorization code, a refresh token) and the bearer to
/// wherever `Location` points, http or another host; a 3xx is returned as an error instead.
pub(crate) fn http_client(timeout: Duration) -> reqwest::Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(timeout)
        .redirect(Policy::none())
        .build()
}

async fn send<R: DeserializeOwned>(req: RequestBuilder) -> Result<R, SyncError> {
    let resp = req
        .send()
        .await
        .map_err(|e| SyncError::Unreachable(e.to_string()))?;
    check(resp.status())?;
    resp.json().await.map_err(|e| {
        if e.is_decode() {
            SyncError::Protocol
        } else {
            SyncError::Unreachable(e.to_string())
        }
    })
}

fn check(status: StatusCode) -> Result<(), SyncError> {
    match status.as_u16() {
        200..=299 => Ok(()),
        300..=399 => Err(SyncError::Unreachable(
            "redirect: configure the final URL".into(),
        )),
        401 => Err(SyncError::Unauthorized),
        403 => Err(SyncError::Forbidden),
        408 => Err(SyncError::Unreachable("request timed out (408)".into())),
        409 => Err(SyncError::CursorAhead),
        429 => Err(SyncError::RateLimited),
        code @ 400..=499 => Err(SyncError::Rejected(code)),
        code => Err(SyncError::Server(code)),
    }
}

/// `GET /v1/config` carries no token: a 401 or 403 there comes from something in front of the
/// server, which a new login cannot fix.
fn anonymous(e: SyncError) -> SyncError {
    match e {
        SyncError::Unauthorized => SyncError::Unreachable("refused by a proxy (401)".into()),
        SyncError::Forbidden => SyncError::Unreachable("refused by a proxy (403)".into()),
        e => e,
    }
}

impl<T: TokenSource> SyncServer for HttpServer<T> {
    async fn info(&self) -> Result<ServerInfo, SyncError> {
        send(self.http.get(format!("{}/v1/config", self.base_url)))
            .await
            .map_err(anonymous)
    }

    async fn push(&self, changes: &[Change]) -> Result<PushResponse, SyncError> {
        let body = PushRequest {
            client_version: env!("CARGO_PKG_VERSION").into(),
            changes: changes.to_vec(),
        };
        self.authed(|t| {
            self.http
                .post(format!("{}/v1/changes", self.base_url))
                .bearer_auth(t)
                .json(&body)
        })
        .await
    }

    async fn pull(&self, since: i64, limit: usize) -> Result<PullResponse, SyncError> {
        let url = format!("{}/v1/changes?since={since}&limit={limit}", self.base_url);
        self.authed(|t| self.http.get(&url).bearer_auth(t)).await
    }
}
