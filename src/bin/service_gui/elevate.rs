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
//! Per-action privilege elevation.
//!
//! The tray itself always runs unelevated; only the individual service verb is
//! raised.  An accidental long-lived root GUI is therefore impossible, and a
//! cancelled prompt is reported as "cancelled" rather than as a failure.

use std::path::Path;

use super::service::Outcome;

/// pkexec's exit code when the authorisation dialog is dismissed.
#[cfg(unix)]
const PKEXEC_CANCELLED: i32 = 126;

#[cfg(unix)]
pub fn run_elevated(binary: &Path, args: &[String]) -> Result<Outcome, String> {
    use std::process::Command;

    // Already root (the tray was started with sudo, or this is an appliance
    // image): no point asking again.
    if is_root() {
        return super::service::run_direct(binary, args);
    }

    let out = Command::new("pkexec")
        .arg(binary)
        .args(args)
        .output()
        .map_err(|e| {
            format!(
                "cannot run pkexec: {e}\n\
                 System-scope services need elevation. Install polkit, or manage \
                 this instance in user scope."
            )
        })?;

    let mut text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&err);
    }

    let cancelled = out.status.code() == Some(PKEXEC_CANCELLED);
    Ok(Outcome {
        ok: out.status.success(),
        output: if cancelled {
            "Authorisation cancelled.".to_string()
        } else {
            text
        },
        cancelled,
        command: String::new(),
    })
}

#[cfg(unix)]
fn is_root() -> bool {
    // No libc dependency: /proc/self is owned by the effective uid on Linux,
    // and `id -u` covers everything else.
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .is_some_and(|s| s.trim() == "0")
}

/// Windows has no per-command `sudo`: the verb is re-launched through
/// `ShellExecuteEx` with the `runas` verb, which raises the UAC prompt.
///
/// The elevated child does not inherit our stdout, so it writes its combined
/// output to a temp file that this side reads back once the process exits.
#[cfg(windows)]
pub fn run_elevated(binary: &Path, args: &[String]) -> Result<Outcome, String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, HANDLE, WAIT_OBJECT_0},
        System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE},
        UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
        UI::WindowsAndMessaging::SW_HIDE,
    };

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    // One file per call: a restart can wait for many minutes, and an action on
    // another instance meanwhile must not write to the same file.
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let log = std::env::temp_dir().join(format!("dicom-gateway-tray-{}-{call}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);

    // cmd.exe performs the redirection; the gateway itself writes plain stdout.
    let quoted: Vec<String> = args
        .iter()
        .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
        .collect();
    let command_line = format!(
        "/c \"\"{}\" {} > \"{}\" 2>&1\"",
        binary.display(),
        quoted.join(" "),
        log.display()
    );

    let verb = wide(std::ffi::OsStr::new("runas"));
    let file = wide(std::ffi::OsStr::new("cmd.exe"));
    let params = wide(std::ffi::OsStr::new(&command_line));

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = SW_HIDE;

    // SAFETY: every pointer field references a NUL-terminated buffer that
    // outlives the call, and `info` is fully initialised above.
    let launched = unsafe { ShellExecuteExW(&mut info) };
    if launched == 0 {
        let err = std::io::Error::last_os_error();
        let cancelled = err.raw_os_error() == Some(ERROR_CANCELLED as i32);
        return Ok(Outcome {
            ok: false,
            output: if cancelled {
                "Elevation cancelled.".to_string()
            } else {
                format!("cannot elevate: {err}")
            },
            cancelled,
            command: String::new(),
        });
    }

    let process: HANDLE = info.hProcess;
    let mut code: u32 = 1;
    // SAFETY: `process` is a live handle from a successful ShellExecuteExW with
    // SEE_MASK_NOCLOSEPROCESS, closed exactly once below.
    unsafe {
        if WaitForSingleObject(process, INFINITE) == WAIT_OBJECT_0 {
            GetExitCodeProcess(process, &mut code);
        }
        CloseHandle(process);
    }

    let output = std::fs::read_to_string(&log).unwrap_or_default().trim().to_string();
    let _ = std::fs::remove_file(&log);

    Ok(Outcome {
        ok: code == 0,
        output,
        cancelled: false,
        command: String::new(),
    })
}
