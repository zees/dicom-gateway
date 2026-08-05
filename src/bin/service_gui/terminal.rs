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
//! Open a terminal running `dicom-gateway attach`.
//!
//! This is the least portable corner of the tray: launching a terminal has no
//! standard, and every emulator spells "run this command" differently.  The
//! table below is a best effort; `DICOM_GATEWAY_TERMINAL` overrides it, and a
//! failure surfaces the command so it can be copied rather than dying silently.

use std::{path::Path, process::Command};

/// `(program, argument that introduces the command)`.
///
/// Ordered by how likely the emulator is to be the session's own: the generic
/// Debian alternative first, then desktop defaults, then popular standalones.
#[cfg(unix)]
const TERMINALS: &[(&str, &str)] = &[
    ("x-terminal-emulator", "-e"),
    ("konsole", "-e"),
    ("gnome-terminal", "--"),
    ("xfce4-terminal", "-x"),
    ("mate-terminal", "-x"),
    ("alacritty", "-e"),
    ("kitty", "--"),
    ("wezterm", "start"),
    ("foot", "-e"),
    ("xterm", "-e"),
];

/// Command line the user can copy if no terminal can be launched.
pub fn attach_command(config: &Path) -> String {
    format!(
        "{} --config {} attach",
        super::service::gateway_binary().display(),
        config.display()
    )
}

#[cfg(unix)]
pub fn open_attach(config: &Path) -> Result<(), String> {
    let gateway = super::service::gateway_binary();
    let args = [
        gateway.display().to_string(),
        "--config".to_string(),
        config.display().to_string(),
        "attach".to_string(),
    ];

    // An explicit override wins: `DICOM_GATEWAY_TERMINAL="foo --bar {cmd}"`.
    if let Ok(template) = std::env::var("DICOM_GATEWAY_TERMINAL")
        && !template.trim().is_empty()
    {
        return spawn_template(&template, &args);
    }

    if let Ok(term) = std::env::var("TERMINAL")
        && !term.trim().is_empty()
        && let Some(flag) = TERMINALS.iter().find(|(p, _)| *p == term).map(|(_, f)| *f)
        && spawn(&term, flag, &args).is_ok()
    {
        return Ok(());
    }

    for (program, flag) in TERMINALS {
        if which(program) && spawn(program, flag, &args).is_ok() {
            return Ok(());
        }
    }

    Err(format!(
        "No terminal emulator found. Run this yourself, or set \
         DICOM_GATEWAY_TERMINAL:\n  {}",
        attach_command(config)
    ))
}

#[cfg(unix)]
fn spawn(program: &str, flag: &str, args: &[String]) -> std::io::Result<()> {
    Command::new(program).arg(flag).args(args).spawn().map(|_| ())
}

#[cfg(unix)]
fn spawn_template(template: &str, args: &[String]) -> Result<(), String> {
    let command = args.join(" ");
    let line = if template.contains("{cmd}") {
        template.replace("{cmd}", &command)
    } else {
        format!("{template} {command}")
    };

    let mut parts = line.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| "DICOM_GATEWAY_TERMINAL is empty".to_string())?;

    Command::new(program)
        .args(parts)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("cannot run {program}: {e}"))
}

#[cfg(unix)]
fn which(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
        })
        .unwrap_or(false)
}

#[cfg(windows)]
pub fn open_attach(config: &Path) -> Result<(), String> {
    let gateway = super::service::gateway_binary();

    // Windows Terminal when it is present, otherwise a plain console.
    let attempts: [(&str, Vec<String>); 2] = [
        (
            "wt.exe",
            vec![
                gateway.display().to_string(),
                "--config".into(),
                config.display().to_string(),
                "attach".into(),
            ],
        ),
        (
            "cmd.exe",
            vec![
                "/c".into(),
                "start".into(),
                "DICOM Gateway".into(),
                gateway.display().to_string(),
                "--config".into(),
                config.display().to_string(),
                "attach".into(),
            ],
        ),
    ];

    for (program, args) in attempts {
        if Command::new(program).args(&args).spawn().is_ok() {
            return Ok(());
        }
    }

    Err(format!(
        "Could not open a terminal. Run this yourself:\n  {}",
        attach_command(config)
    ))
}
