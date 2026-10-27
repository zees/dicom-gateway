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
//! Sessions, passwords and CSRF for the admin UI.
//!
//! These accounts are not the `[auth]` JWT clients. Those are AE-title-scoped
//! credentials for moving data; these are people who administer the gateway,
//! and the two must never be one credential store.
//!
//! Sessions live in memory only. A restart logs everyone out, which is the
//! correct behaviour for a process whose configuration may just have changed
//! underneath the session.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use argon2::{
    password_hash::{phc::PasswordHash, PasswordHasher, PasswordVerifier},
    Argon2,
};

/// Cookie carrying the session token.
///
/// No `__Host-` prefix: that requires the `Secure` attribute, which cannot be
/// set on a plain-HTTP loopback listener — the configuration this UI runs in by
/// default. `Secure` is added whenever the listener is HTTPS.
pub const SESSION_COOKIE: &str = "dgadmin_session";

/// Header carrying the CSRF token on state-changing requests.
pub const CSRF_HEADER: &str = "x-csrf-token";

/// Failures from one address before it is locked out.
const MAX_FAILURES: u32 = 5;
/// Window in which those failures have to happen.
const FAILURE_WINDOW: Duration = Duration::from_secs(900);
/// How long a locked-out address stays locked out.
const LOCKOUT: Duration = Duration::from_secs(300);

/// A hash to verify against when the account does not exist.
///
/// Without it, an unknown user is rejected in microseconds while a known one
/// costs a full argon2 verification, and the difference enumerates accounts.
/// This is the hash of a password nobody has; the verification always fails.
const DUMMY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$fN/hRwPzN0rTwuATg9TEdg$zRehvuEuQ9FCijA4WAu+BpjrH2AafmsM/AuZYS4wA50";

// ── Accounts ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Account {
    pub name: String,
    /// argon2id PHC string.
    pub hash: String,
}

impl Account {
    /// Accounts from configuration, minus any without a usable hash.
    ///
    /// An entry with an empty `password_hash` is a placeholder the operator has
    /// not finished filling in; treating it as an account that can never log in
    /// is safer than treating it as one that can.
    pub fn from_config(users: &[crate::config::AdminUserConfig]) -> Vec<Account> {
        users
            .iter()
            .filter(|u| !u.password_hash.trim().is_empty())
            .map(|u| Account {
                name: u.name.trim().to_string(),
                hash: u.password_hash.trim().to_string(),
            })
            .collect()
    }
}

/// Hash a password into a PHC string with a fresh random salt.
pub fn hash_password(password: &str) -> anyhow::Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow::anyhow!("cannot hash password: {e}"))
}

/// Verify a password against the named account.
///
/// Always performs one argon2 verification, whether or not the account exists,
/// so the answer takes the same time either way.
pub fn verify(accounts: &[Account], name: &str, password: &str) -> bool {
    let account = accounts.iter().find(|a| a.name == name);
    let hash = account.map(|a| a.hash.as_str()).unwrap_or(DUMMY_HASH);

    let parsed = match PasswordHash::new(hash) {
        Ok(parsed) => parsed,
        Err(e) => {
            // A malformed hash in the config must never let anyone in.
            tracing::warn!(user = name, error = %e, "Unusable password hash in [[admin.users]]");
            return false;
        }
    };

    let ok = Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok();

    ok && account.is_some()
}

// ── Sessions ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub user: String,
    pub csrf: String,
}

struct Session {
    user: String,
    csrf: String,
    expires: Instant,
}

pub struct Sessions {
    ttl: Duration,
    inner: Mutex<HashMap<String, Session>>,
}

impl Sessions {
    pub fn new(ttl: Duration) -> Self {
        Self { ttl, inner: Mutex::new(HashMap::new()) }
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Open a session, returning `(token, csrf)`.
    pub fn create(&self, user: &str) -> (String, String) {
        let token = random_token();
        let csrf = random_token();
        let mut sessions = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune(&mut sessions);
        sessions.insert(
            token.clone(),
            Session {
                user: user.to_string(),
                csrf: csrf.clone(),
                expires: Instant::now() + self.ttl,
            },
        );
        (token, csrf)
    }

    /// The session behind a token, if it exists and has not expired.
    pub fn lookup(&self, token: &str) -> Option<SessionInfo> {
        let mut sessions = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        prune(&mut sessions);
        sessions.get(token).map(|s| SessionInfo {
            user: s.user.clone(),
            csrf: s.csrf.clone(),
        })
    }

    pub fn remove(&self, token: &str) {
        let mut sessions = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        sessions.remove(token);
    }
}

fn prune(sessions: &mut HashMap<String, Session>) {
    let now = Instant::now();
    sessions.retain(|_, s| s.expires > now);
}

/// 256 bits from the thread CSPRNG, hex encoded.
pub fn random_token() -> String {
    let bytes: [u8; 32] = rand::random();
    hex::encode(bytes)
}

pub use dicom_gateway::config_edit::constant_time_eq;

// ── Login throttle ────────────────────────────────────────────────────────────

struct Attempts {
    failures: u32,
    window_started: Instant,
    locked_until: Option<Instant>,
}

/// Per-source failed-login counter.
///
/// Keyed on the peer address. Behind a proxy that would be one key for
/// everyone, which is another reason the admin listener is never meant to sit
/// behind the DICOMWeb reverse proxy.
pub struct LoginThrottle {
    inner: Mutex<HashMap<IpAddr, Attempts>>,
}

impl LoginThrottle {
    pub fn new() -> Self {
        Self { inner: Mutex::new(HashMap::new()) }
    }

    /// How long this address must wait, or `None` when it may try now.
    pub fn locked_for(&self, ip: IpAddr) -> Option<Duration> {
        let mut attempts = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = attempts.get(&ip)?;
        let until = entry.locked_until?;
        let now = Instant::now();
        if until > now {
            Some(until - now)
        } else {
            attempts.remove(&ip);
            None
        }
    }

    pub fn record_failure(&self, ip: IpAddr) {
        let now = Instant::now();
        let mut attempts = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = attempts.entry(ip).or_insert(Attempts {
            failures: 0,
            window_started: now,
            locked_until: None,
        });

        if now.duration_since(entry.window_started) > FAILURE_WINDOW {
            entry.failures = 0;
            entry.window_started = now;
        }

        entry.failures += 1;
        if entry.failures >= MAX_FAILURES {
            entry.locked_until = Some(now + LOCKOUT);
            entry.failures = 0;
            entry.window_started = now;
        }
    }

    pub fn record_success(&self, ip: IpAddr) {
        let mut attempts = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        attempts.remove(&ip);
    }
}

// ── Cookies ───────────────────────────────────────────────────────────────────

/// Value of one cookie from a `Cookie` header.
pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name).then(|| value.trim())
    })
}

/// `Set-Cookie` value opening a session.
///
/// It names no `Path`: the browser then scopes it to the directory of the
/// `/login` it was set by — `/` directly, the prefix behind a reverse proxy —
/// so two instances under different prefixes of one host keep their sessions
/// apart. `/login` and `/logout` sit at the same depth, so both agree on it.
pub fn session_cookie(token: &str, ttl: Duration, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Max-Age={}{secure}",
        ttl.as_secs()
    )
}

/// `Set-Cookie` value closing a session.
pub fn clearing_cookie(secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Max-Age=0{secure}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_verifies_against_its_own_hash_and_nothing_else() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"), "{hash}");

        let accounts = vec![Account { name: "op".into(), hash }];
        assert!(verify(&accounts, "op", "correct horse battery staple"));
        assert!(!verify(&accounts, "op", "Correct horse battery staple"));
        assert!(!verify(&accounts, "op", ""));
    }

    #[test]
    fn an_unknown_account_is_rejected_and_still_costs_a_verification() {
        let accounts = vec![Account {
            name: "op".into(),
            hash: hash_password("hunter2").unwrap(),
        }];
        assert!(!verify(&accounts, "nobody", "hunter2"));
        // The dummy hash must be parseable, or unknown users would take the
        // cheap path out of `verify` and become distinguishable by timing.
        assert!(PasswordHash::new(DUMMY_HASH).is_ok());
    }

    #[test]
    fn an_account_without_a_hash_is_not_an_account() {
        let users = vec![
            crate::config::AdminUserConfig { name: "ghost".into(), password_hash: "  ".into(), audit_reader: false },
            crate::config::AdminUserConfig {
                name: "op".into(),
                password_hash: hash_password("x").unwrap(),
                audit_reader: false,
            },
        ];
        let accounts = Account::from_config(&users);
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].name, "op");
    }

    #[test]
    fn a_malformed_hash_never_authenticates() {
        let accounts = vec![Account { name: "op".into(), hash: "not-a-phc-string".into() }];
        assert!(!verify(&accounts, "op", "anything"));
    }

    #[test]
    fn sessions_expire() {
        let sessions = Sessions::new(Duration::from_millis(40));
        let (token, csrf) = sessions.create("op");
        let found = sessions.lookup(&token).expect("fresh session");
        assert_eq!(found.user, "op");
        assert_eq!(found.csrf, csrf);

        std::thread::sleep(Duration::from_millis(60));
        assert!(sessions.lookup(&token).is_none(), "expired session must not resolve");
    }

    #[test]
    fn logging_out_invalidates_the_token() {
        let sessions = Sessions::new(Duration::from_secs(60));
        let (token, _) = sessions.create("op");
        sessions.remove(&token);
        assert!(sessions.lookup(&token).is_none());
    }

    #[test]
    fn tokens_are_unique_and_long() {
        let sessions = Sessions::new(Duration::from_secs(60));
        let (a, _) = sessions.create("op");
        let (b, _) = sessions.create("op");
        assert_ne!(a, b);
        assert_eq!(a.len(), 64, "256 bits of hex");
    }

    #[test]
    fn repeated_failures_lock_an_address_out() {
        let throttle = LoginThrottle::new();
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        assert!(throttle.locked_for(ip).is_none());

        for _ in 0..MAX_FAILURES {
            throttle.record_failure(ip);
        }
        assert!(throttle.locked_for(ip).is_some(), "must lock out after {MAX_FAILURES} failures");

        // A different address is unaffected.
        let other: IpAddr = "192.0.2.8".parse().unwrap();
        assert!(throttle.locked_for(other).is_none());
    }

    #[test]
    fn a_successful_login_clears_the_counter() {
        let throttle = LoginThrottle::new();
        let ip: IpAddr = "192.0.2.9".parse().unwrap();
        for _ in 0..(MAX_FAILURES - 1) {
            throttle.record_failure(ip);
        }
        throttle.record_success(ip);
        for _ in 0..(MAX_FAILURES - 1) {
            throttle.record_failure(ip);
        }
        assert!(throttle.locked_for(ip).is_none(), "counter must have restarted");
    }

    #[test]
    fn cookies_are_parsed_out_of_a_header() {
        let header = "theme=dark; dgadmin_session=abc123; other=1";
        assert_eq!(cookie_value(header, SESSION_COOKIE), Some("abc123"));
        assert_eq!(cookie_value(header, "missing"), None);
        assert_eq!(cookie_value("dgadmin_session=solo", SESSION_COOKIE), Some("solo"));
    }

    #[test]
    fn the_cookie_is_secure_only_over_tls() {
        let plain = session_cookie("t", Duration::from_secs(60), false);
        assert!(!plain.contains("Secure"));
        assert!(plain.contains("HttpOnly") && plain.contains("SameSite=Strict"));

        let tls = session_cookie("t", Duration::from_secs(60), true);
        assert!(tls.contains("; Secure"));
    }

    #[test]
    fn constant_time_compare_still_compares() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "abcd"));
    }
}

