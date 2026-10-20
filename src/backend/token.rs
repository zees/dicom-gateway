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
//! The fallback credential of a relaying backend (plan 17), replaceable at
//! runtime through the admin API (plan 40).
//!
//! The runtime token lives in memory only: writing `config.toml` would trip
//! the config watcher and restart the instance, which is what replacing it at
//! runtime avoids. After a restart the `config.toml` value applies again.

use std::sync::{Arc, OnceLock, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Longest token accepted: the PS3.7 User Identity length field is a u16.
pub const MAX_TOKEN_LEN: usize = u16::MAX as usize;

/// The credential an operation presents to the backend.
pub enum Credential<'a> {
    /// The client's own token, relayed unchanged.
    Client(&'a str),
    /// The backend's fallback token, for a client that presented none.
    Fallback(Arc<str>),
    None,
}

impl Credential<'_> {
    pub fn as_deref(&self) -> Option<&str> {
        match self {
            Credential::Client(token) => Some(token),
            Credential::Fallback(token) => Some(token),
            Credential::None => None,
        }
    }
}

/// Called with the token a replacement retired.
type OnReplace = Box<dyn Fn(&str) + Send + Sync>;

/// The fallback credential a relaying backend presents for clients that
/// presented none: the `config.toml` value, optionally replaced at runtime
/// through the admin API.
pub struct FallbackToken {
    /// Which backend, for the status: `"dicomweb"` or `"dimse"`.
    backend: &'static str,
    configured: Option<Arc<str>>,
    runtime: RwLock<Option<Runtime>>,
    on_replace: OnceLock<OnReplace>,
}

struct Runtime {
    token: Arc<str>,
    set_unix: u64,
}

/// What the backend currently falls back to. Never carries the token itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TokenStatus {
    pub backend: &'static str,
    /// `"runtime"`, `"config"` or `"none"`.
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_unix: Option<u64>,
    /// The `exp` claim, when the token reads as a JWT. Not verified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_unix: Option<u64>,
}

impl FallbackToken {
    pub fn new(backend: &'static str, configured: Option<&str>) -> Self {
        Self {
            backend,
            configured: configured.map(Arc::from),
            runtime: RwLock::new(None),
            on_replace: OnceLock::new(),
        }
    }

    /// Have `f` called with every token a [`set`](Self::set) or
    /// [`clear`](Self::clear) retires. Only the first call takes effect.
    pub fn on_replace(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.on_replace.set(Box::new(f));
    }

    /// The runtime token if one is set, else the configured one.
    pub fn current(&self) -> Option<Arc<str>> {
        let runtime = self.runtime.read().unwrap_or_else(PoisonError::into_inner);
        runtime.as_ref().map(|r| Arc::clone(&r.token)).or_else(|| self.configured.clone())
    }

    /// Replace the fallback token until [`clear`](Self::clear) or a restart.
    pub fn set(&self, token: &str) -> Result<TokenStatus, String> {
        validate(token)?;
        let old = self.current();
        *self.runtime.write().unwrap_or_else(PoisonError::into_inner) =
            Some(Runtime { token: Arc::from(token), set_unix: unix_now() });
        self.retired(old);
        Ok(self.status())
    }

    /// Drop the runtime token: the configured one, if any, applies again.
    pub fn clear(&self) -> TokenStatus {
        let old = self.current();
        *self.runtime.write().unwrap_or_else(PoisonError::into_inner) = None;
        self.retired(old);
        self.status()
    }

    fn retired(&self, old: Option<Arc<str>>) {
        if let (Some(old), Some(f)) = (old, self.on_replace.get())
            && self.current().as_deref() != Some(&*old)
        {
            f(&old);
        }
    }

    pub fn status(&self) -> TokenStatus {
        let runtime = self.runtime.read().unwrap_or_else(PoisonError::into_inner);
        let (source, token, set_unix) = match (runtime.as_ref(), &self.configured) {
            (Some(r), _) => ("runtime", Some(&*r.token), Some(r.set_unix)),
            (None, Some(token)) => ("config", Some(&**token), None),
            (None, None) => ("none", None, None),
        };
        TokenStatus {
            backend: self.backend,
            source,
            fingerprint: token.map(fingerprint),
            set_unix,
            expires_unix: token.and_then(jwt_expiry),
        }
    }
}

/// A token has to fit a User Identity sub-item and an `Authorization` header.
fn validate(token: &str) -> Result<(), String> {
    if token.is_empty() {
        return Err("the token is empty".into());
    }
    if token.len() > MAX_TOKEN_LEN {
        return Err(format!("the token is longer than {MAX_TOKEN_LEN} bytes"));
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("the token contains whitespace or control characters".into());
    }
    Ok(())
}

/// The first 12 hex characters of the token's SHA-256: enough to match it
/// against what was pushed, not enough to recover it.
pub fn fingerprint(token: &str) -> String {
    let mut hex = hex::encode(Sha256::digest(token.as_bytes()));
    hex.truncate(12);
    hex
}

/// The `exp` claim of a JWT, read without verifying it.
fn jwt_expiry(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&json).ok()?;
    claims.get("exp")?.as_u64()
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn jwt(claims: &str) -> String {
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!("{}.{}.sig", b64(r#"{"alg":"HS256"}"#), b64(claims))
    }

    #[test]
    fn a_runtime_token_overrides_the_configured_one_until_cleared() {
        let token = FallbackToken::new("dicomweb", Some("from-config"));
        assert_eq!(token.current().as_deref(), Some("from-config"));
        assert_eq!(token.status().source, "config");

        token.set("from-api").unwrap();
        assert_eq!(token.current().as_deref(), Some("from-api"));
        let status = token.status();
        assert_eq!(status.source, "runtime");
        assert_eq!(status.fingerprint.as_deref(), Some(&*fingerprint("from-api")));
        assert!(status.set_unix.is_some());

        token.clear();
        assert_eq!(token.current().as_deref(), Some("from-config"));
        assert_eq!(token.status().set_unix, None);
    }

    #[test]
    fn without_a_configured_token_clear_leaves_none() {
        let token = FallbackToken::new("dimse", None);
        assert_eq!(token.status().source, "none");
        token.set("abc").unwrap();
        let status = token.clear();
        assert_eq!(status.source, "none");
        assert_eq!(status.fingerprint, None);
        assert!(token.current().is_none());
    }

    #[test]
    fn the_status_never_carries_the_token() {
        let secret = "s3cr3t-value-that-must-not-leak";
        let token = FallbackToken::new("dicomweb", None);
        let status = token.set(secret).unwrap();
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains(secret), "{json}");
        assert_eq!(fingerprint(secret).len(), 12);
    }

    #[test]
    fn the_expiry_is_read_from_a_jwt_and_ignored_otherwise() {
        let token = FallbackToken::new("dicomweb", None);
        assert_eq!(token.set(&jwt(r#"{"sub":"gw","exp":1792486800}"#)).unwrap().expires_unix, Some(1792486800));
        assert_eq!(token.set(&jwt(r#"{"sub":"gw"}"#)).unwrap().expires_unix, None);
        assert_eq!(token.set("opaque-token").unwrap().expires_unix, None);
        assert_eq!(token.set("a.b.c").unwrap().expires_unix, None);
    }

    #[test]
    fn unusable_tokens_are_refused() {
        let token = FallbackToken::new("dimse", Some("kept"));
        assert!(token.set("").is_err());
        assert!(token.set("two words").is_err());
        assert!(token.set("line\nbreak").is_err());
        assert!(token.set(&"x".repeat(MAX_TOKEN_LEN + 1)).is_err());
        assert!(token.set(&"x".repeat(MAX_TOKEN_LEN)).is_ok());
        token.clear();
        assert_eq!(token.current().as_deref(), Some("kept"), "a refused token changes nothing");
    }

    #[test]
    fn a_replacement_reports_the_retired_token() {
        let token = FallbackToken::new("dimse", Some("a"));
        let retired = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&retired);
        token.on_replace(move |old| seen.lock().unwrap().push(old.to_string()));

        token.set("b").unwrap();
        token.set("b").unwrap(); // the same token again retires nothing
        token.clear();
        assert_eq!(*retired.lock().unwrap(), ["a", "b"]);
    }
}
