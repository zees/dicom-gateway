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
//! `dicom-gateway admin passwd` — mint an argon2id hash for an operator
//! account.
//!
//! Prints a ready-to-paste `[[admin.users]]` block rather than editing the
//! configuration file. Writing the file is the browser editor's job, and doing
//! it from two places before that exists would mean two `toml_edit`
//! round-trips to keep in step.

use std::io::{IsTerminal, Write};

use anyhow::{bail, Result};

/// Shortest password accepted.
///
/// Not a policy statement — just a floor low enough to stay out of the
/// operator's way and high enough that argon2 is not guarding four characters.
const MIN_LENGTH: usize = 8;

pub fn run(name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() {
        bail!("Account name must not be empty");
    }

    let password = prompt("Password: ")?;
    if password.chars().count() < MIN_LENGTH {
        bail!("Password must be at least {MIN_LENGTH} characters");
    }
    let again = prompt("Repeat password: ")?;
    if password != again {
        bail!("Passwords do not match");
    }

    let hash = super::auth::hash_password(&password)?;

    println!();
    println!("Add this to the instance's configuration file:");
    println!();
    println!("[[admin.users]]");
    println!("name = \"{name}\"");
    println!("password_hash = \"{hash}\"");
    println!();
    println!("The gateway reads accounts at startup, so restart the instance afterwards.");

    Ok(())
}

/// Read a password without echoing it.
///
/// Falls back to a plain line read when stdin is not a terminal, so the
/// command still works from a script or a pipe.
fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    std::io::stdout().flush()?;

    if !std::io::stdin().is_terminal() {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }

    let password = read_hidden();
    println!();
    password
}

/// Raw-mode key loop, so nothing appears on screen or in the scrollback.
fn read_hidden() -> Result<String> {
    use crossterm::{
        event::{read, Event, KeyCode, KeyEventKind, KeyModifiers},
        terminal::{disable_raw_mode, enable_raw_mode},
    };

    /// Leaves the terminal usable whatever happens in the loop, including a
    /// `?` return or a panic — a shell left in raw mode is unusable.
    struct RawGuard;
    impl Drop for RawGuard {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }

    enable_raw_mode()?;
    let _guard = RawGuard;

    let mut password = String::new();
    loop {
        let Event::Key(key) = read()? else { continue };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match key.code {
            KeyCode::Enter => break,
            KeyCode::Backspace => {
                password.pop();
            }
            KeyCode::Esc => bail!("Cancelled"),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                bail!("Cancelled")
            }
            KeyCode::Char(c) => password.push(c),
            _ => {}
        }
    }

    Ok(password)
}
