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
//! Paths and identifiers derived from a config file.
//!
//! Lives in the library rather than the gateway binary because the tray
//! application has to agree with the running service about where an instance's
//! log files and observe socket are, without linking the gateway itself.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::config::{base_dir, instance_name};

/// Directory an instance writes its log files to.
///
/// `log_dir` is the configured `[log] dir` if the caller has one; otherwise the
/// default `logs` folder next to the config.
pub fn log_dir(config_path: &Path, configured: Option<&Path>) -> PathBuf {
    match configured {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => base_dir(config_path).join(dir),
        None => base_dir(config_path).join("logs"),
    }
}

/// Newest log file for an instance, or `None` if it has never logged.
///
/// The gateway opens a **new** file on every start, named
/// `<YYYYMMDD>_<HHMMSS>_<stem>.log`.  That timestamp prefix sorts
/// lexicographically, so the newest file is the string maximum — no `stat`
/// calls needed.
pub fn latest_log_file(config_path: &Path, configured_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = log_dir(config_path, configured_dir);
    let suffix = format!("_{}.log", instance_name(config_path));

    std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&suffix))
        })
        .max_by(|a, b| a.file_name().cmp(&b.file_name()))
}

/// `sockaddr_un.sun_path` is 108 bytes on Linux and 104 on the BSDs; bind()
/// fails outright above that.  Stay well clear of both.
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 96;

/// Short, stable discriminator for a config path.
///
/// Two deployments can each hold a `gateway.toml`, so the fallback socket name
/// has to distinguish them by full path, not just by stem.
#[cfg(unix)]
fn path_digest(config_path: &Path) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(config_path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    hex::encode(&digest[..4])
}

/// Observe endpoint an instance publishes on, absent an explicit override.
///
/// Normally this sits in the deployment folder next to the config, which keeps
/// everything an instance owns in one place.  A deeply nested folder would
/// overrun the unix socket path limit, so those fall back to the runtime
/// directory under a name derived from the config path.
///
/// The gateway and the tray application both call this, so the rule has to be
/// a pure function of the (absolute) config path — no probing, no state.
pub fn observe_socket(config_path: &Path) -> PathBuf {
    let instance = instance_name(config_path);

    #[cfg(windows)]
    {
        // Named pipes live in their own namespace, so no length problem.
        PathBuf::from(format!(r"\\.\pipe\dicom-gateway-{instance}"))
    }

    #[cfg(unix)]
    {
        let in_place = base_dir(config_path).join(format!(".dicom-gateway-{instance}.sock"));
        if in_place.as_os_str().len() <= MAX_SOCKET_PATH {
            return in_place;
        }

        let runtime = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        runtime.join(format!(
            "dicom-gateway-{}-{instance}.sock",
            path_digest(config_path)
        ))
    }
}

// ── Service scope and state ───────────────────────────────────────────────────
//
// Shared verbatim with the tray application, which reads them out of
// `dicom-gateway service status --json`.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Per-user service: no elevation, stops at logout unless lingering is on.
    #[default]
    User,
    /// System-wide service: starts at boot, every verb needs elevation.
    System,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    NotInstalled,
    Stopped,
    StartPending,
    Running,
    StopPending,
    Failed,
}

impl RunState {
    pub fn label(self) -> &'static str {
        match self {
            RunState::NotInstalled => "not installed",
            RunState::Stopped => "stopped",
            RunState::StartPending => "starting",
            RunState::Running => "running",
            RunState::StopPending => "stopping",
            RunState::Failed => "failed",
        }
    }

    pub fn is_installed(self) -> bool {
        self != RunState::NotInstalled
    }

    /// A verb is in flight; the UI should keep polling rather than settle.
    pub fn is_transient(self) -> bool {
        matches!(self, RunState::StartPending | RunState::StopPending)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    /// Instance name — the config file stem.
    pub instance: String,
    /// Platform service identifier (systemd unit / SCM service name).
    pub unit: String,
    pub scope: Scope,
    pub state: RunState,
    /// Starts automatically at boot / login.
    pub enabled: bool,
    /// Detail for `Failed`, or any diagnostic worth surfacing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_dir_defaults_next_to_the_config() {
        assert_eq!(
            log_dir(Path::new("/srv/gw/archive.toml"), None),
            PathBuf::from("/srv/gw/logs")
        );
    }

    #[test]
    fn relative_log_dir_anchors_at_the_config() {
        assert_eq!(
            log_dir(Path::new("/srv/gw/archive.toml"), Some(Path::new("var/log"))),
            PathBuf::from("/srv/gw/var/log")
        );
    }

    #[test]
    fn absolute_log_dir_wins() {
        assert_eq!(
            log_dir(Path::new("/srv/gw/archive.toml"), Some(Path::new("/var/log/gw"))),
            PathBuf::from("/var/log/gw")
        );
    }

    #[test]
    fn config_without_a_parent_falls_back_to_cwd() {
        assert_eq!(log_dir(Path::new("config.toml"), None), PathBuf::from("./logs"));
    }

    #[cfg(unix)]
    #[test]
    fn observe_socket_sits_next_to_the_config() {
        assert_eq!(
            observe_socket(Path::new("/srv/gw/archive.toml")),
            PathBuf::from("/srv/gw/.dicom-gateway-archive.sock")
        );
    }

    #[cfg(unix)]
    #[test]
    fn deep_paths_fall_back_within_the_socket_length_limit() {
        let deep = PathBuf::from(format!("/{}/gateway.toml", "nested/".repeat(30)));
        let sock = observe_socket(&deep);

        assert!(
            sock.as_os_str().len() <= MAX_SOCKET_PATH,
            "fallback is still too long: {}",
            sock.display()
        );
        assert!(sock.to_string_lossy().ends_with("-gateway.sock"));
        assert_ne!(sock.parent(), deep.parent());
    }

    #[cfg(unix)]
    #[test]
    fn fallback_distinguishes_same_stem_in_different_folders() {
        let a = PathBuf::from(format!("/{}/a/gateway.toml", "nested/".repeat(30)));
        let b = PathBuf::from(format!("/{}/b/gateway.toml", "nested/".repeat(30)));
        assert_ne!(observe_socket(&a), observe_socket(&b));
    }

    #[test]
    fn status_json_matches_the_documented_shape() {
        let json = r#"{"instance":"gateway","unit":"dicom-gateway-gateway.service",
                       "scope":"user","state":"running","enabled":true}"#;
        let parsed: ServiceStatus = serde_json::from_str(json).expect("parse");
        assert_eq!(parsed.state, RunState::Running);
        assert_eq!(parsed.scope, Scope::User);
        assert!(parsed.enabled);
        assert!(parsed.detail.is_none());
    }
}
