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
use base64::Engine as _;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use sha2::{Sha256, Digest};

use crate::config::AuthConfig;

#[derive(Debug, Serialize, Deserialize)]
struct GatewayClaims {
    sub: String,
    iat: u64,
    /// Expiry, seconds since the epoch. Absent on tokens issued before plan 31,
    /// which therefore never expire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exp: Option<u64>,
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

/// Generate an HMAC-SHA256 signed JWT for the given AE title, expiring at
/// `exp` (seconds since the epoch) when given.
///
/// `secret_key_hex` must be 64 hex characters (32 bytes).
// Called by the admin UI's Clients page through the library; the gateway
// binary's own copy of this module never issues tokens.
#[allow(dead_code)]
pub fn generate_token(secret_key_hex: &str, ae_title: &str, exp: Option<u64>) -> Result<String> {
    let key_bytes = hex::decode(secret_key_hex)
        .map_err(|e| anyhow::anyhow!("Invalid secret key hex: {e}"))?;
    let key = EncodingKey::from_secret(&key_bytes);
    let claims = GatewayClaims {
        sub: ae_title.to_string(),
        iat: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        exp,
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
/// A token that carries an expiry must also verify against the `[auth]` key
/// and not have expired; one without (issued before plan 31) is accepted on
/// the hash alone, as it always was.
pub fn validate_token(auth: &AuthConfig, token: &str) -> Result<String, AuthError> {
    let presented_hash = hash_token(token);
    let client = auth
        .clients
        .iter()
        .find(|c| !c.token_hash.is_empty() && c.token_hash == presented_hash)
        .ok_or(AuthError::Unauthorized)?;

    if carries_expiry(token) {
        let key = hex::decode(auth.secret_key.trim()).map_err(|_| AuthError::Unauthorized)?;
        let mut validation = Validation::new(Algorithm::HS256);
        validation.leeway = 0;
        validation.validate_exp = true;
        validation.set_required_spec_claims(&["exp", "sub"]);
        decode::<GatewayClaims>(token, &DecodingKey::from_secret(&key), &validation)
            .map_err(|_| AuthError::Unauthorized)?;
    }

    Ok(client.ae_title.clone())
}

/// Whether a client certificate may be used with the token its peer
/// presented: its common name must be the token's subject (plan 31).
///
/// Nothing to compare — no certificate, no validated token, binding off —
/// passes: the certificate was already verified by the TLS handshake.
pub fn certificate_matches_token(
    auth: Option<&AuthConfig>,
    subject: Option<&str>,
    certificate_cn: Option<&str>,
) -> Result<(), String> {
    match (auth, subject, certificate_cn) {
        (Some(auth), Some(subject), Some(cn)) if auth.bind_identity && cn.trim() != subject => Err(format!(
            "the client certificate is issued to {cn:?}, the token to {subject:?} ([auth] bind_identity)"
        )),
        _ => Ok(()),
    }
}

/// Whether the token's payload has an `exp` claim. Read without verifying:
/// it only decides whether the verification that follows is required.
fn carries_expiry(token: &str) -> bool {
    token
        .split('.')
        .nth(1)
        .and_then(|payload| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok())
        .and_then(|json| serde_json::from_slice::<serde_json::Value>(&json).ok())
        .is_some_and(|claims| claims.get("exp").is_some())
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
                token_hash: hash_token(token),
                ..Default::default()
            }],
            bind_identity: true,
        }
    }

    #[test]
    fn round_trip_validate() {
        let key = generate_secret_key();
        let token = generate_token(&key, "MY_SCU", None).unwrap();
        let auth = AuthConfig {
            secret_key: key,
            clients: vec![ClientAuthConfig {
                ae_title: "MY_SCU".to_string(),
                token_hash: hash_token(&token),
                ..Default::default()
            }],
            bind_identity: true,
        };
        assert_eq!(validate_token(&auth, &token).unwrap(), "MY_SCU");
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn auth_for(key: &str, token: &str) -> AuthConfig {
        AuthConfig {
            secret_key: key.to_string(),
            clients: vec![ClientAuthConfig {
                ae_title: "CT1".to_string(),
                token_hash: hash_token(token),
                ..Default::default()
            }],
            bind_identity: true,
        }
    }

    #[test]
    fn a_token_within_its_lifetime_is_accepted() {
        let key = generate_secret_key();
        let token = generate_token(&key, "CT1", Some(now() + 3600)).unwrap();
        assert_eq!(validate_token(&auth_for(&key, &token), &token).unwrap(), "CT1");
    }

    #[test]
    fn an_expired_token_is_refused_even_though_its_hash_is_registered() {
        let key = generate_secret_key();
        let token = generate_token(&key, "CT1", Some(now() - 10)).unwrap();
        assert!(validate_token(&auth_for(&key, &token), &token).is_err());
    }

    /// Tokens issued before plan 31 carry no `exp` and keep working, even
    /// after the signing key was replaced.
    #[test]
    fn an_old_token_without_expiry_is_still_accepted() {
        let token = generate_token(&generate_secret_key(), "CT1", None).unwrap();
        let auth = auth_for(&generate_secret_key(), &token);
        assert_eq!(validate_token(&auth, &token).unwrap(), "CT1");
    }

    #[test]
    fn an_expiring_token_signed_with_another_key_is_refused() {
        let token = generate_token(&generate_secret_key(), "CT1", Some(now() + 3600)).unwrap();
        let auth = auth_for(&generate_secret_key(), &token);
        assert!(validate_token(&auth, &token).is_err());
    }

    #[test]
    fn a_client_without_a_token_matches_nothing() {
        let auth = AuthConfig {
            secret_key: generate_secret_key(),
            clients: vec![ClientAuthConfig { ae_title: "ADOPTED".into(), ..Default::default() }],
            bind_identity: true,
        };
        assert!(validate_token(&auth, "").is_err());
    }

    #[test]
    fn a_certificate_must_name_the_tokens_subject_while_binding_is_on() {
        let mut auth = auth_for(&generate_secret_key(), "t");
        assert!(certificate_matches_token(Some(&auth), Some("CT1"), Some("CT1")).is_ok());
        assert!(certificate_matches_token(Some(&auth), Some("CT1"), Some("CT9")).is_err());
        // Nothing to compare.
        assert!(certificate_matches_token(Some(&auth), Some("CT1"), None).is_ok());
        assert!(certificate_matches_token(Some(&auth), None, Some("CT9")).is_ok());
        assert!(certificate_matches_token(None, Some("CT1"), Some("CT9")).is_ok());
        auth.bind_identity = false;
        assert!(certificate_matches_token(Some(&auth), Some("CT1"), Some("CT9")).is_ok());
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
            bind_identity: true,
        };
        assert!(validate_token(&auth, "any-token").is_err());
    }
}
