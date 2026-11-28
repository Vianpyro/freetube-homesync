//! Bearer-token verification against an OIDC issuer's JWKS.
//!
//! Errors never carry the token or its claims.

use std::str::FromStr;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{Jwk, JwkSet, KeyOperations, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};

/// At most one JWKS refresh per this interval, whatever the tokens say.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

const ALLOWED_ALGORITHMS: [Algorithm; 7] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

pub struct AuthConfig {
    pub issuer: String,
    pub audience: String,
    /// `(claim, value)`: the claim must equal the value or be an array containing it.
    pub required_claim: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub iss: String,
    pub sub: String,
}

#[derive(thiserror::Error, Debug)]
pub enum AuthError {
    #[error("invalid token")]
    Invalid,
    #[error("forbidden")]
    Forbidden,
    #[error("jwks unavailable")]
    Jwks,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
}

pub struct Verifier {
    cfg: AuthConfig,
    jwks: RwLock<JwkSet>,
    jwks_uri: Option<String>,
    http: reqwest::Client,
    /// Held across a refresh so concurrent unknown-kid tokens trigger a single fetch.
    last_refresh: Mutex<Option<Instant>>,
    min_refresh: Duration,
}

/// Error text with its causes; only URLs and transport details, never tokens.
fn describe(e: &reqwest::Error) -> String {
    let mut text = e.to_string();
    let mut cause = std::error::Error::source(e);
    while let Some(c) = cause {
        text.push_str(": ");
        text.push_str(&c.to_string());
        cause = c.source();
    }
    text
}

async fn get_json<T: DeserializeOwned>(http: &reqwest::Client, url: &str) -> Result<T, String> {
    let resp = http.get(url).send().await.map_err(|e| describe(&e))?;
    resp.error_for_status()
        .map_err(|e| describe(&e))?
        .json()
        .await
        .map_err(|e| describe(&e))
}

/// Runs `attempt` until it succeeds, at most `1 + retries` times, sleeping `first`, then twice
/// as long each time, between tries; each failure is logged (its text must hold no secret).
pub async fn with_backoff<T, F: Future<Output = Result<T, String>>>(
    mut attempt: impl FnMut() -> F,
    first: Duration,
    retries: u32,
) -> Result<T, String> {
    let mut delay = first;
    for _ in 0..retries {
        match attempt().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                tracing::warn!(error = %e, retry_in_s = delay.as_secs(), "attempt failed, retrying")
            }
        }
        tokio::time::sleep(delay).await;
        delay *= 2;
    }
    attempt().await
}

/// Equal, or equal once one trailing slash is ignored on either side.
fn same_issuer(a: &str, b: &str) -> bool {
    a.strip_suffix('/').unwrap_or(a) == b.strip_suffix('/').unwrap_or(b)
}

impl Verifier {
    /// Resolves `jwks_uri` from `{issuer}/.well-known/openid-configuration` and loads the keys.
    ///
    /// The issuer the IdP advertises (which may differ from `cfg.issuer` by one trailing slash)
    /// becomes the expected token `iss`.
    pub async fn discover(cfg: AuthConfig, http: reqwest::Client) -> Result<Self, AuthError> {
        Self::discover_explained(cfg, http)
            .await
            .map_err(|_| AuthError::Jwks)
    }

    /// Same as [`Verifier::discover`], with a human-readable cause for operator logs.
    pub async fn discover_explained(
        mut cfg: AuthConfig,
        http: reqwest::Client,
    ) -> Result<Self, String> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            cfg.issuer.trim_end_matches('/')
        );
        let doc: Discovery = get_json(&http, &url).await?;
        if !same_issuer(&doc.issuer, &cfg.issuer) {
            // mix-up protection
            return Err(format!(
                "discovery document issuer {:?} does not match the configured one",
                doc.issuer
            ));
        }
        cfg.issuer = doc.issuer;
        let jwks = get_json(&http, &doc.jwks_uri).await?;
        Ok(Self {
            cfg,
            jwks: RwLock::new(jwks),
            jwks_uri: Some(doc.jwks_uri),
            http,
            last_refresh: Mutex::new(None),
            min_refresh: MIN_REFRESH_INTERVAL,
        })
    }

    /// The issuer tokens must carry (the IdP's own spelling when discovered).
    pub fn issuer(&self) -> &str {
        &self.cfg.issuer
    }

    /// Test hook: shortens the refresh throttle so expiry can be tested without sleeping.
    #[doc(hidden)]
    #[must_use]
    pub fn with_min_refresh_interval(mut self, interval: Duration) -> Self {
        self.min_refresh = interval;
        self
    }

    /// Fixed key set, never refreshed (tests).
    pub fn with_jwks(cfg: AuthConfig, jwks: JwkSet) -> Self {
        Self {
            cfg,
            jwks: RwLock::new(jwks),
            jwks_uri: None,
            http: reqwest::Client::new(),
            last_refresh: Mutex::new(None),
            min_refresh: MIN_REFRESH_INTERVAL,
        }
    }

    pub async fn verify(&self, bearer: &str) -> Result<Identity, AuthError> {
        let header = jsonwebtoken::decode_header(bearer).map_err(|_| AuthError::Invalid)?;
        if !ALLOWED_ALGORITHMS.contains(&header.alg) {
            return Err(AuthError::Invalid);
        }
        let kid = header.kid.ok_or(AuthError::Invalid)?;
        let jwk = self.find_key(&kid).await?;
        if !key_fits(&jwk, header.alg) {
            return Err(AuthError::Invalid);
        }
        let key = DecodingKey::from_jwk(&jwk).map_err(|_| AuthError::Invalid)?;

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.cfg.issuer]);
        validation.set_audience(&[&self.cfg.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        validation.leeway = 60;
        let claims = jsonwebtoken::decode::<Value>(bearer, &key, &validation)
            .map_err(|_| AuthError::Invalid)?
            .claims;

        if let Some((name, value)) = &self.cfg.required_claim
            && !claim_matches(&claims[name.as_str()], value)
        {
            return Err(AuthError::Forbidden);
        }
        let sub = claims["sub"].as_str().ok_or(AuthError::Invalid)?;
        Ok(Identity {
            iss: self.cfg.issuer.clone(),
            sub: sub.to_owned(),
        })
    }

    async fn find_key(&self, kid: &str) -> Result<Jwk, AuthError> {
        if let Some(jwk) = self.jwks.read().await.find(kid) {
            return Ok(jwk.clone());
        }
        self.refresh().await?;
        let jwks = self.jwks.read().await;
        jwks.find(kid).cloned().ok_or(AuthError::Invalid)
    }

    /// Refetches the JWKS unless one was attempted in the last minute (failures count too).
    async fn refresh(&self) -> Result<(), AuthError> {
        let Some(uri) = &self.jwks_uri else {
            return Ok(());
        };
        let mut last = self.last_refresh.lock().await;
        if last.is_some_and(|t| t.elapsed() < self.min_refresh) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let fresh = get_json(&self.http, uri)
            .await
            .map_err(|_| AuthError::Jwks)?;
        *self.jwks.write().await = fresh;
        Ok(())
    }
}

fn claim_matches(claim: &Value, wanted: &str) -> bool {
    match claim {
        Value::String(s) => s == wanted,
        Value::Array(items) => items.iter().any(|v| v.as_str() == Some(wanted)),
        _ => false,
    }
}

/// The key must be meant for signatures and, when it pins an algorithm, for this one.
fn key_fits(jwk: &Jwk, alg: Algorithm) -> bool {
    let common = &jwk.common;
    let alg_ok = common
        .key_algorithm
        .is_none_or(|k| Algorithm::from_str(&k.to_string()).ok() == Some(alg));
    let use_ok = !matches!(common.public_key_use, Some(PublicKeyUse::Encryption));
    let ops_ok = common
        .key_operations
        .as_ref()
        .is_none_or(|ops| ops.contains(&KeyOperations::Verify));
    alg_ok && use_ok && ops_ok
}
