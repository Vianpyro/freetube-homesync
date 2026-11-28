#![allow(dead_code)] // shared by several integration-test crates, each uses a subset

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::EncodeRsaPrivateKey as _;
use rsa::traits::PublicKeyParts;

pub const KID: &str = "test-key";

/// A throwaway identity provider: key generated per run, nothing secret is committed.
pub struct TestIdp {
    pub jwks: JwkSet,
    kid: String,
    alg: Algorithm,
    key: EncodingKey,
}

impl TestIdp {
    pub fn new() -> Self {
        Self::with_kid(KID)
    }

    /// Ed25519 key.
    pub fn with_kid(kid: &str) -> Self {
        let signing = SigningKey::generate(&mut rand::rngs::OsRng);
        let der = signing.to_pkcs8_der().expect("encode test key");
        let jwk = serde_json::json!({
            "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": kid,
            "x": URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes()),
        });
        Self::build(
            kid,
            Algorithm::EdDSA,
            jwk,
            EncodingKey::from_ed_der(der.as_bytes()),
        )
    }

    /// RSA-2048 key, signs RS256 by default (what most OIDC providers do).
    pub fn rsa() -> Self {
        let private = rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("rsa key");
        let der = private.to_pkcs1_der().expect("encode rsa key");
        let public = private.to_public_key();
        let jwk = serde_json::json!({
            "kty": "RSA", "alg": "RS256", "use": "sig", "kid": KID,
            "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
            "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
        });
        Self::build(
            KID,
            Algorithm::RS256,
            jwk,
            EncodingKey::from_rsa_der(der.as_bytes()),
        )
    }

    fn build(kid: &str, alg: Algorithm, jwk: serde_json::Value, key: EncodingKey) -> Self {
        Self {
            jwks: serde_json::from_value(serde_json::json!({ "keys": [jwk] })).expect("jwks"),
            kid: kid.to_owned(),
            alg,
            key,
        }
    }

    pub fn token(&self, claims: serde_json::Value) -> String {
        self.token_with_alg(self.alg, claims)
    }

    /// Signs with `alg` (which must suit the key family), whatever the JWK says.
    pub fn token_with_alg(&self, alg: Algorithm, claims: serde_json::Value) -> String {
        let mut header = Header::new(alg);
        header.kid = Some(self.kid.clone());
        jsonwebtoken::encode(&header, &claims, &self.key).expect("sign test token")
    }
}
