#![allow(dead_code)] // shared by several integration-test crates, each uses a subset

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::SigningKey;
use ed25519_dalek::pkcs8::EncodePrivateKey;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, EncodingKey, Header};

pub const KID: &str = "test-key";

/// A throwaway identity provider: Ed25519 key generated per run, nothing secret is committed.
pub struct TestIdp {
    pub jwks: JwkSet,
    kid: String,
    key: EncodingKey,
}

impl TestIdp {
    pub fn new() -> Self {
        Self::with_kid(KID)
    }

    pub fn with_kid(kid: &str) -> Self {
        let signing = SigningKey::generate(&mut rand::rngs::OsRng);
        let der = signing.to_pkcs8_der().expect("encode test key");
        let jwk = serde_json::json!({
            "kty": "OKP", "crv": "Ed25519", "alg": "EdDSA", "use": "sig", "kid": kid,
            "x": URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes()),
        });
        Self {
            jwks: serde_json::from_value(serde_json::json!({ "keys": [jwk] })).expect("jwks"),
            kid: kid.to_owned(),
            key: EncodingKey::from_ed_der(der.as_bytes()),
        }
    }

    pub fn token(&self, claims: serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::EdDSA);
        header.kid = Some(self.kid.clone());
        jsonwebtoken::encode(&header, &claims, &self.key).expect("sign test token")
    }
}
