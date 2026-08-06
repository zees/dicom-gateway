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
//! Cross-platform service management for a single configuration file.
//!
//! Every instance in a deployment folder is managed independently: the config
//! file's stem is the instance name, and the service runs **in place** — its
//! `ExecStart` points at the binary and the `.toml` where they already sit, so
//! `logs/` and the archive stay next to the config.
//!
//! All of the privileged work lives here rather than in the tray application,
//! which only decides whether elevation is needed and shells out to
//! `dicom-gateway service <verb>`.  That keeps one implementation of the
//! platform logic, makes it scriptable, and gives elevation a single
//! well-defined boundary.

use anyhow::{anyhow, Result};
use clap::Subcommand;
use std::path::{Path, PathBuf};

// The wire types live in the library so the tray application, which parses
// `service status --json`, shares them verbatim instead of restating them.
pub use dicom_gateway::instance::{RunState, Scope, ServiceStatus};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

// ── CLI surface ───────────────────────────────────────────────────────────────

/// clap wrapper for [`Scope`], which lives in the library and therefore cannot
/// derive `ValueEnum` without pulling clap into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, Default)]
pub enum ScopeArg {
    #[default]
    User,
    System,
}

impl From<ScopeArg> for Scope {
    fn from(a: ScopeArg) -> Self {
        match a {
            ScopeArg::User => Scope::User,
            ScopeArg::System => Scope::System,
        }
    }
}

impl From<Scope> for ScopeArg {
    fn from(s: Scope) -> Self {
        match s {
            Scope::User => ScopeArg::User,
            Scope::System => ScopeArg::System,
        }
    }
}

#[derive(Debug, Clone, Subcommand)]
pub enum ServiceCommand {
    /// Install the service, enable it at boot and start it
    Install {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
        /// Account the service runs as (system scope, unix only).
        /// Defaults to the invoking user so the in-place `logs/` and archive
        /// directories stay writable.
        #[arg(long)]
        user: Option<String>,
        /// Install without enabling autostart at boot
        #[arg(long)]
        manual: bool,
    },
    /// Stop, disable and remove the service
    Uninstall {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
    },
    /// Start the service
    Start {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
    },
    /// Stop the service
    Stop {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
    },
    /// Restart the service
    Restart {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
    },
    /// Report installation and run state
    Status {
        #[arg(long, value_enum, default_value_t = ScopeArg::User)]
        scope: ScopeArg,
        /// Machine-readable output (consumed by the tray application)
        #[arg(long)]
        json: bool,
    },
}

impl ServiceCommand {
    pub fn scope(&self) -> Scope {
        match self {
            ServiceCommand::Install { scope, .. }
            | ServiceCommand::Uninstall { scope }
            | ServiceCommand::Start { scope }
            | ServiceCommand::Stop { scope }
            | ServiceCommand::Restart { scope }
            | ServiceCommand::Status { scope, .. } => (*scope).into(),
        }
    }
}

// ── Instance identity ─────────────────────────────────────────────────────────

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

/// Everything the platform backends need to describe one instance.
#[derive(Debug, Clone)]
pub struct InstanceSpec {
    /// Sanitised config stem.
    pub instance: String,
    /// Absolute path to the config file.
    pub config: PathBuf,
    /// Directory the service runs in — the config file's directory.
    ///
    /// Read by the unix backend only, which writes both into the systemd unit.
    /// The SCM stores the image path itself, so `windows.rs` never needs them.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub working_dir: PathBuf,
    /// Absolute path to the gateway binary.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub binary: PathBuf,
}

impl InstanceSpec {
    pub fn for_config(config_path: &Path) -> Result<Self> {
        let config = std::path::absolute(config_path)
            .unwrap_or_else(|_| config_path.to_path_buf());
        let working_dir = crate::config::base_dir(&config);
        let binary = std::env::current_exe()
            .map_err(|e| anyhow!("Cannot determine the gateway binary path: {e}"))?;

        Ok(Self {
            instance: sanitize_instance(&crate::config::instance_name(&config)),
            config,
            working_dir,
            binary,
        })
    }
}

// ── Dispatch ──────────────────────────────────────────────────────────────────

pub fn dispatch(command: &ServiceCommand, config_path: &Path) -> Result<()> {
    let spec = InstanceSpec::for_config(config_path)?;
    let scope = command.scope();

    match command {
        ServiceCommand::Install { user, manual, .. } => {
            let notes = platform::install(&spec, scope, user.as_deref(), *manual)?;
            println!(
                "Service '{}' installed ({} scope) for {}.",
                platform::unit_name(&spec.instance),
                scope.as_str(),
                spec.config.display()
            );
            for note in notes {
                println!("note: {note}");
            }
            Ok(())
        }
        ServiceCommand::Uninstall { .. } => {
            platform::uninstall(&spec, scope)?;
            println!("Service '{}' removed.", platform::unit_name(&spec.instance));
            Ok(())
        }
        ServiceCommand::Start { .. } => {
            platform::start(&spec, scope)?;
            println!("Service '{}' started.", platform::unit_name(&spec.instance));
            Ok(())
        }
        ServiceCommand::Stop { .. } => {
            platform::stop(&spec, scope)?;
            println!("Service '{}' stopped.", platform::unit_name(&spec.instance));
            Ok(())
        }
        ServiceCommand::Restart { .. } => {
            platform::restart(&spec, scope)?;
            println!("Service '{}' restarted.", platform::unit_name(&spec.instance));
            Ok(())
        }
        ServiceCommand::Status { json, .. } => {
            let status = platform::status(&spec, scope)?;
            if *json {
                println!("{}", serde_json::to_string(&status)?);
            } else {
                println!(
                    "{} [{}] {}{}",
                    status.unit,
                    status.scope.as_str(),
                    status.state.label(),
                    if status.enabled { ", enabled at boot" } else { "" }
                );
                if let Some(detail) = &status.detail {
                    println!("  {detail}");
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_ordinary_names() {
        assert_eq!(sanitize_instance("gateway"), "gateway");
        assert_eq!(sanitize_instance("archive"), "archive");
        assert_eq!(sanitize_instance("site-1_prod.v2"), "site-1_prod.v2");
    }

    #[test]
    fn sanitize_replaces_separators_and_spaces() {
        assert_eq!(sanitize_instance("my config"), "my-config");
        assert_eq!(sanitize_instance("a/b"), "a-b");
        assert_eq!(sanitize_instance("a\\b"), "a-b");
        assert_eq!(sanitize_instance("a@b"), "a-b");
    }

    #[test]
    fn sanitize_strips_leading_and_trailing_punctuation() {
        // `..` would otherwise escape the unit directory, and a leading dot
        // produces a hidden unit file systemd will not load.
        assert_eq!(sanitize_instance(".."), "dicom-gateway");
        assert_eq!(sanitize_instance(".hidden"), "hidden");
        assert_eq!(sanitize_instance("-lead"), "lead");
        assert_eq!(sanitize_instance("trail-"), "trail");
    }

    #[test]
    fn sanitize_falls_back_on_empty() {
        assert_eq!(sanitize_instance(""), "dicom-gateway");
        assert_eq!(sanitize_instance("///"), "dicom-gateway");
    }

    #[test]
    fn sanitize_caps_length() {
        let long = "x".repeat(300);
        assert_eq!(sanitize_instance(&long).len(), 180);
    }
}
