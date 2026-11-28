//! Bearer-token verification against an OIDC issuer's JWKS.
//!
//! Errors never carry the token or its claims.

use std::time::{Duration, Instant};

use jsonwebtoken::jwk::JwkSet;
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
}

async fn get_json<T: DeserializeOwned>(http: &reqwest::Client, url: &str) -> Result<T, AuthError> {
    let resp = http.get(url).send().await.map_err(|_| AuthError::Jwks)?;
    resp.error_for_status()
        .map_err(|_| AuthError::Jwks)?
        .json()
        .await
        .map_err(|_| AuthError::Jwks)
}

impl Verifier {
    /// Resolves `jwks_uri` from `{issuer}/.well-known/openid-configuration` and loads the keys.
    pub async fn discover(cfg: AuthConfig, http: reqwest::Client) -> Result<Self, AuthError> {
        let url = format!(
            "{}/.well-known/openid-configuration",
            cfg.issuer.trim_end_matches('/')
        );
        let doc: Discovery = get_json(&http, &url).await?;
        if doc.issuer != cfg.issuer {
            return Err(AuthError::Jwks); // mix-up protection
        }
        let jwks = get_json(&http, &doc.jwks_uri).await?;
        Ok(Self {
            cfg,
            jwks: RwLock::new(jwks),
            jwks_uri: Some(doc.jwks_uri),
            http,
            last_refresh: Mutex::new(None),
        })
    }

    /// Fixed key set, never refreshed (tests).
    pub fn with_jwks(cfg: AuthConfig, jwks: JwkSet) -> Self {
        Self {
            cfg,
            jwks: RwLock::new(jwks),
            jwks_uri: None,
            http: reqwest::Client::new(),
            last_refresh: Mutex::new(None),
        }
    }

    pub async fn verify(&self, bearer: &str) -> Result<Identity, AuthError> {
        let header = jsonwebtoken::decode_header(bearer).map_err(|_| AuthError::Invalid)?;
        if !ALLOWED_ALGORITHMS.contains(&header.alg) {
            return Err(AuthError::Invalid);
        }
        let kid = header.kid.ok_or(AuthError::Invalid)?;
        let jwk = self.find_key(&kid).await?;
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

    async fn find_key(&self, kid: &str) -> Result<jsonwebtoken::jwk::Jwk, AuthError> {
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
        if last.is_some_and(|t| t.elapsed() < MIN_REFRESH_INTERVAL) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let fresh = get_json(&self.http, uri).await?;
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
