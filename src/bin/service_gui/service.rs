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
//! Drive `dicom-gateway service <verb>`.
//!
//! The tray never writes a unit file or talks to the SCM itself: all of that
//! lives in the gateway binary, behind one command-line surface that is equally
//! usable from a shell.  This module only decides *which* command to run and
//! whether it needs elevating.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use dicom_gateway::instance::{Scope, ServiceStatus};

use super::elevate;

/// Run a child without giving it a console window.
///
/// The tray is a GUI-subsystem binary, so it owns no console for a console-mode
/// child to inherit and Windows allocates a fresh one — a window that pops up
/// and vanishes for the lifetime of every call — and an action can run several
/// in a row.
///
/// Only for the calls whose output the tray reads itself.  `Observe` is
/// launched to be *seen*, and must keep its window.
fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// The scopes this platform actually has, in the order the UI offers them.
///
/// Windows has no user-scope services — the SCM is machine-wide — so a "user"
/// row there could only ever produce `Windows has no user-scope services` from
/// every verb, the status poll included.  Offering the choice would be offering
/// a row that cannot work.
#[cfg(windows)]
pub const SCOPES: &[Scope] = &[Scope::System];
#[cfg(not(windows))]
pub const SCOPES: &[Scope] = &[Scope::User, Scope::System];

/// The scope a newly discovered instance starts in.  `--system` asks for system
/// scope; where that is the only scope, the flag is redundant but harmless.
pub fn default_scope(system_requested: bool) -> Scope {
    if system_requested {
        Scope::System
    } else {
        SCOPES[0]
    }
}

/// The verbs the tray can invoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Enable,
    Disable,
}

impl Verb {
    pub fn label(self) -> &'static str {
        match self {
            Verb::Install => "install",
            Verb::Uninstall => "uninstall",
            Verb::Start => "start",
            Verb::Stop => "stop",
            Verb::Restart => "restart",
            Verb::Enable => "enable",
            Verb::Disable => "disable",
        }
    }

    /// Verbs that change machine-wide state need elevation in system scope.
    /// Status queries never do, which is why polling stays prompt-free.
    fn args(self, scope: Scope, config: &Path) -> Vec<String> {
        let base = match self {
            Verb::Install => vec!["service", "install"],
            Verb::Uninstall => vec!["service", "uninstall"],
            Verb::Start => vec!["service", "start"],
            Verb::Stop => vec!["service", "stop"],
            Verb::Restart => vec!["service", "restart"],
            // Autostart is toggled by reinstalling with or without --manual;
            // the gateway has no separate enable verb.
            Verb::Enable => vec!["service", "install"],
            Verb::Disable => vec!["service", "install"],
        };

        let mut args: Vec<String> = vec!["--config".into(), config.display().to_string()];
        args.extend(base.into_iter().map(String::from));
        args.push("--scope".into());
        args.push(scope.as_str().into());
        if self == Verb::Disable {
            args.push("--manual".into());
        }
        args
    }
}

/// Locate the gateway binary that goes with this tray build.
///
/// Prefers a sibling of the tray executable — a deployment folder holds both —
/// and falls back to `PATH`.
pub fn gateway_binary() -> PathBuf {
    let exe_name = if cfg!(windows) { "dicom-gateway.exe" } else { "dicom-gateway" };

    if let Ok(me) = std::env::current_exe()
        && let Some(dir) = me.parent()
    {
        let sibling = dir.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }

    PathBuf::from(exe_name)
}

pub struct Outcome {
    pub ok: bool,
    /// Combined stdout/stderr, trimmed — the platform's own error text is far
    /// more useful than anything this layer could invent.
    pub output: String,
    /// The user dismissed the elevation prompt; not a failure to report loudly.
    pub cancelled: bool,
    /// The command that ran, so a failed action can be copied into a shell.
    pub command: String,
}

/// Run a verb, elevating if the scope demands it.
pub fn run(verb: Verb, scope: Scope, config: &Path) -> Outcome {
    let binary = gateway_binary();
    let args = verb.args(scope, config);

    let display = format!(
        "{} {}",
        binary.display(),
        args.iter()
            .map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.clone() })
            .collect::<Vec<_>>()
            .join(" ")
    );

    let result = if scope == Scope::System {
        elevate::run_elevated(&binary, &args)
    } else {
        run_direct(&binary, &args)
    };

    match result {
        Ok(outcome) => Outcome { command: display, ..outcome },
        Err(e) => Outcome {
            ok: false,
            output: e,
            cancelled: false,
            command: display,
        },
    }
}

pub fn run_direct(binary: &Path, args: &[String]) -> Result<Outcome, String> {
    let mut cmd = Command::new(binary);
    cmd.args(args);
    let out = quiet(&mut cmd)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", binary.display()))?;

    let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&err);
    }

    Ok(Outcome {
        ok: out.status.success(),
        output: text,
        cancelled: false,
        command: String::new(),
    })
}

/// Query installation and run state.  Never elevates, so it is safe to poll.
///
/// On Windows this asks the SCM directly instead of spawning the gateway: a
/// process launch there costs a third of a second of kernel time once
/// on-access scanners and cloud-sync filters have inspected the image, and the
/// poll makes one per instance per round.
#[cfg(windows)]
pub fn status(scope: Scope, config: &Path) -> Result<ServiceStatus, String> {
    use dicom_gateway::{config::instance_name, instance::sanitize_instance};

    // Same refusal the gateway's `service status` gives, so the row reads the
    // same whichever way it was asked.
    if scope == Scope::User {
        return Err(
            "Windows has no user-scope services — use --scope system (requires Administrator)"
                .to_string(),
        );
    }
    let instance = sanitize_instance(&instance_name(config));
    dicom_gateway::scm::status(&instance, scope).map_err(|e| e.to_string())
}

/// Query installation and run state.  Never elevates, so it is safe to poll.
#[cfg(not(windows))]
pub fn status(scope: Scope, config: &Path) -> Result<ServiceStatus, String> {
    let binary = gateway_binary();
    let mut cmd = Command::new(&binary);
    cmd.args([
        "--config",
        &config.display().to_string(),
        "service",
        "status",
        "--scope",
        scope.as_str(),
        "--json",
    ]);
    let out = quiet(&mut cmd)
        .output()
        .map_err(|e| format!("cannot run {}: {e}", binary.display()))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "status query failed".to_string()
        } else {
            err
        });
    }

    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("cannot parse status output: {e}"))
}

/// Open an instance's configuration file in the desktop's default editor.
///
/// Also the way to repair a configuration that no longer starts, which the
/// browser UI cannot do because such an instance serves no page.
pub fn open_config_file(config: &Path) -> Result<(), String> {
    opener::open(config).map_err(|e| format!("cannot open {}: {e}", config.display()))
}
