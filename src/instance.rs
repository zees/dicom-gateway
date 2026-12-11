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

/// Every log file belonging to an instance, newest first.
///
/// Filtered by the `_<stem>.log` suffix, so several instances sharing one
/// `logs/` folder never see each other's files.  Ordering is by name for the
/// same reason `latest_log_file` is: the timestamp prefix sorts.
pub fn log_files(dir: &Path, stem: &str) -> Vec<PathBuf> {
    let suffix = format!("_{stem}.log");
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&suffix))
        })
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files
}

/// Delete an instance's old log files, by age and then by count.
///
/// `retain_days` of 0 keeps every file regardless of age, `max_files` of 0
/// imposes no count cap; the two are independent because neither bounds the
/// directory on its own — an idle instance ages out, a busy one rolls out.
///
/// The newest file and `keep` (the file a running gateway holds open) survive
/// whatever the limits say.  Returns how many files were removed.
///
/// Called both from the running gateway, after every rotation, and from the
/// tray application's prune button, so it must not assume either context —
/// in particular a file vanishing underneath it is not an error.
pub fn prune_logs(
    dir: &Path,
    stem: &str,
    retain_days: u64,
    max_files: usize,
    keep: Option<&Path>,
) -> usize {
    let cutoff = (retain_days > 0)
        .then(|| {
            std::time::SystemTime::now()
                .checked_sub(std::time::Duration::from_secs(retain_days * 86_400))
        })
        .flatten();

    let files = log_files(dir, stem);
    let mut removed = 0;

    // `skip(1)` is the "newest file" exemption: it is the one being written.
    for (idx, path) in files.iter().enumerate().skip(1) {
        if keep.is_some_and(|k| k == path) {
            continue;
        }

        let too_old = cutoff.is_some_and(|cutoff| {
            path.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|modified| modified < cutoff)
        });
        // `idx` counts newest-first, so everything from `max_files` on is
        // surplus once the age pass has had its say.
        let surplus = max_files > 0 && idx >= max_files;

        if (too_old || surplus) && std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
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

/// Restrict an instance name to characters that are safe in a systemd unit
/// name, an SCM service name and a file name.
///
/// Anything else collapses to `-`, and an empty or all-invalid stem falls back
/// to `dicom-gateway` rather than producing a nameless service.
pub fn sanitize_instance(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // Leading dots and dashes make for unit names systemd will not accept and
    // file names that hide themselves.
    while out.starts_with('.') || out.starts_with('-') {
        out.remove(0);
    }
    out.truncate(180);
    while out.ends_with('.') || out.ends_with('-') {
        out.pop();
    }

    if out.is_empty() {
        "dicom-gateway".to_string()
    } else {
        out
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
    /// The configuration file the installed service runs, read back from the
    /// unit's `ExecStart` or the SCM's image path. `None` when not installed or
    /// not readable.
    ///
    /// The service name is derived from the file stem alone, so two folders
    /// each holding an `archive.toml` map to one service. This is how the tray
    /// tells "installed for this file" from "installed for another one".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
}

/// Which quoting rules a service command line follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandLineRules {
    /// systemd `ExecStart`: double quotes, backslash escapes anything.
    Systemd,
    /// Windows `CommandLineToArgvW`: double quotes; backslashes are literal
    /// except in front of a quote.
    Windows,
}

/// The value of `--config` in a service command line.
pub fn config_arg_from_command_line(line: &str, rules: CommandLineRules) -> Option<PathBuf> {
    let args = split_command_line(line, rules);
    args.windows(2)
        .find(|pair| pair[0] == "--config" || pair[0] == "-c")
        .map(|pair| PathBuf::from(&pair[1]))
}

fn split_command_line(line: &str, rules: CommandLineRules) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_arg = false;
    let mut quoted = false;
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                in_arg = true;
                match rules {
                    CommandLineRules::Systemd => {
                        if let Some(next) = chars.next() {
                            current.push(next);
                        }
                    }
                    CommandLineRules::Windows => {
                        // 2n backslashes + quote -> n backslashes, quote toggles;
                        // 2n+1 backslashes + quote -> n backslashes + literal quote;
                        // backslashes not followed by a quote are literal.
                        let mut count = 1;
                        while chars.peek() == Some(&'\\') {
                            chars.next();
                            count += 1;
                        }
                        if chars.peek() == Some(&'"') {
                            current.extend(std::iter::repeat_n('\\', count / 2));
                            if count % 2 == 1 {
                                chars.next();
                                current.push('"');
                            }
                        } else {
                            current.extend(std::iter::repeat_n('\\', count));
                        }
                    }
                }
            }
            '"' => {
                in_arg = true;
                quoted = !quoted;
            }
            c if c.is_whitespace() && !quoted => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            c => {
                in_arg = true;
                current.push(c);
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_read_back_from_a_systemd_exec_start() {
        let line = "/opt/gw/dicom-gateway --config \"/home/op/My Deployments/archive.toml\" --no-tui run";
        assert_eq!(
            config_arg_from_command_line(line, CommandLineRules::Systemd),
            Some(PathBuf::from("/home/op/My Deployments/archive.toml"))
        );
        let plain = "/opt/gw/dicom-gateway --config /srv/gw/archive.toml --no-tui run";
        assert_eq!(
            config_arg_from_command_line(plain, CommandLineRules::Systemd),
            Some(PathBuf::from("/srv/gw/archive.toml"))
        );
    }

    #[test]
    fn config_is_read_back_from_a_windows_image_path() {
        let line = r#""C:\Program Files\GW\dicom-gateway.exe" --config "C:\Deploy Here\archive.toml""#;
        assert_eq!(
            config_arg_from_command_line(line, CommandLineRules::Windows),
            Some(PathBuf::from(r"C:\Deploy Here\archive.toml"))
        );
        let plain = r"C:\gw\dicom-gateway.exe --config C:\gw\archive.toml";
        assert_eq!(
            config_arg_from_command_line(plain, CommandLineRules::Windows),
            Some(PathBuf::from(r"C:\gw\archive.toml"))
        );
    }

    #[test]
    fn a_command_line_without_config_yields_none() {
        assert_eq!(config_arg_from_command_line("dicom-gateway run", CommandLineRules::Systemd), None);
        assert_eq!(config_arg_from_command_line("", CommandLineRules::Windows), None);
    }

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

    // ── Log retention ─────────────────────────────────────────────────────────

    /// Create a log file whose mtime is `age_days` in the past.
    fn aged_log(dir: &Path, name: &str, age_days: u64) -> PathBuf {
        let path = dir.join(name);
        let file = std::fs::File::create(&path).unwrap();
        file.set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(age_days * 86_400),
        )
        .unwrap();
        path
    }

    #[test]
    fn prune_removes_files_past_the_age_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let old = aged_log(dir.path(), "20250101_120000_gw.log", 90);
        let recent = aged_log(dir.path(), "20260101_120000_gw.log", 5);
        let newest = aged_log(dir.path(), "20260701_120000_gw.log", 60);

        assert_eq!(prune_logs(dir.path(), "gw", 30, 0, None), 1);
        assert!(!old.exists());
        assert!(recent.exists());
        // Newest by name, so the file a running gateway would hold open — kept
        // despite being well past the cutoff.
        assert!(newest.exists());
    }

    #[test]
    fn prune_keeps_the_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let newest = aged_log(dir.path(), "20260701_120000_gw.log", 0);
        let open = aged_log(dir.path(), "20260101_120000_gw.log", 90);
        let stale = aged_log(dir.path(), "20250101_120000_gw.log", 90);

        assert_eq!(prune_logs(dir.path(), "gw", 30, 0, Some(&open)), 1);
        assert!(newest.exists());
        assert!(open.exists());
        assert!(!stale.exists());
    }

    #[test]
    fn prune_caps_the_file_count() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=6 {
            aged_log(dir.path(), &format!("2026070{day}_120000_gw.log"), 0);
        }

        assert_eq!(prune_logs(dir.path(), "gw", 0, 2, None), 4);
        let left = log_files(dir.path(), "gw");
        assert_eq!(left.len(), 2);
        // Newest first: the two survivors are the two newest.
        assert!(left[0].ends_with("20260706_120000_gw.log"));
        assert!(left[1].ends_with("20260705_120000_gw.log"));
    }

    #[test]
    fn zero_limits_delete_nothing() {
        let dir = tempfile::tempdir().unwrap();
        for day in 1..=4 {
            aged_log(dir.path(), &format!("2026070{day}_120000_gw.log"), 400);
        }

        assert_eq!(prune_logs(dir.path(), "gw", 0, 0, None), 0);
        assert_eq!(log_files(dir.path(), "gw").len(), 4);
    }

    #[test]
    fn prune_stays_inside_one_instance() {
        let dir = tempfile::tempdir().unwrap();
        let mine = aged_log(dir.path(), "20250101_120000_gw.log", 90);
        let theirs = aged_log(dir.path(), "20250101_120000_other.log", 90);
        aged_log(dir.path(), "20260701_120000_gw.log", 0);

        assert_eq!(prune_logs(dir.path(), "gw", 30, 0, None), 1);
        assert!(!mine.exists());
        assert!(theirs.exists(), "pruning crossed instance boundaries");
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
