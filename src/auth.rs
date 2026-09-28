/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! JWT-based client authentication: token generation, hashing, and validation.

use anyhow::Result;
use jsonwebtoken::{encode, Header, EncodingKey};
use serde::{Deserialize, Serialize};
use sha2::{Sha256, Digest};

use crate::config::AuthConfig;

#[derive(Debug, Serialize, Deserialize)]
struct GatewayClaims {
    sub: String,
    iat: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    // Reserved for middleware use when no token is presented.
    #[allow(dead_code)]
    #[error("missing or malformed token")]
    Missing,
    #[error("token not recognized")]
    Unauthorized,
}

/// Generate a cryptographically random 32-byte secret key, returned as hex.
// Called by the admin config editor through the library; the gateway
// binary's own copy of this module never issues tokens.
#[allow(dead_code)]
pub fn generate_secret_key() -> String {
    // ThreadRng (used by `random()`) is a CSPRNG, suitable for key material.
    let key: [u8; 32] = rand::random();
    hex::encode(key)
}

/// Generate an HMAC-SHA256 signed JWT for the given AE title.
///
/// `secret_key_hex` must be 64 hex characters (32 bytes).
// Called by the admin config editor through the library; the gateway
// binary's own copy of this module never issues tokens.
#[allow(dead_code)]
pub fn generate_token(secret_key_hex: &str, ae_title: &str) -> Result<String> {
    let key_bytes = hex::decode(secret_key_hex)
        .map_err(|e| anyhow::anyhow!("Invalid secret key hex: {e}"))?;
    let key = EncodingKey::from_secret(&key_bytes);
    let claims = GatewayClaims {
        sub: ae_title.to_string(),
        iat: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    };
    encode(&Header::default(), &claims, &key)
        .map_err(|e| anyhow::anyhow!("JWT encoding failed: {e}"))
}

/// Compute hex(SHA-256(token)) for storage and lookup.
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    hex::encode(hasher.finalize())
}

/// Validate a presented token against the auth config.
///
/// Returns the registered `ae_title` if the token hash matches a known client.
pub fn validate_token(auth: &AuthConfig, token: &str) -> Result<String, AuthError> {
    let presented_hash = hash_token(token);
    auth.clients
        .iter()
        .find(|c| c.token_hash == presented_hash)
        .map(|c| c.ae_title.clone())
        .ok_or(AuthError::Unauthorized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClientAuthConfig;

    fn make_auth(ae_title: &str, token: &str) -> AuthConfig {
        AuthConfig {
            secret_key: generate_secret_key(),
            clients: vec![ClientAuthConfig {
                ae_title: ae_title.to_string(),
                description: String::new(),
                token_hash: hash_token(token),
            }],
        }
    }

    #[test]
    fn round_trip_validate() {
        let key = generate_secret_key();
        let token = generate_token(&key, "MY_SCU").unwrap();
        let auth = AuthConfig {
            secret_key: key,
            clients: vec![ClientAuthConfig {
                ae_title: "MY_SCU".to_string(),
                description: String::new(),
                token_hash: hash_token(&token),
            }],
        };
        assert_eq!(validate_token(&auth, &token).unwrap(), "MY_SCU");
    }

    #[test]
    fn wrong_token_is_rejected() {
        let auth = make_auth("MY_SCU", "correct-token");
        assert!(matches!(
            validate_token(&auth, "wrong-token"),
            Err(AuthError::Unauthorized)
        ));
    }

    #[test]
    fn empty_client_list_rejects_everything() {
        let auth = AuthConfig {
            secret_key: generate_secret_key(),
            clients: vec![],
        };
        assert!(validate_token(&auth, "any-token").is_err());
    }
}
