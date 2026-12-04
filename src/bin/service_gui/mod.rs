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
//! `dicom-gateway-tray` — manage every gateway instance in a deployment folder
//! from the system tray.
//!
//! Scans its working directory for `*.toml`, shows one row per configuration,
//! and offers install/uninstall, start/stop, log access and TUI attach for
//! each.  It performs no privileged work itself: every service verb goes
//! through `dicom-gateway service <verb>`, elevated per action when the scope
//! demands it.
//!
//! On Linux this splits into two processes — a tray host and a window child —
//! because a window there can only appear and disappear by being created and
//! destroyed.  See the [`host`] module for why.  Windows and macOS run the
//! tray and the window together and simply hide the window.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod app;
mod autostart;
mod cert;
mod discovery;
mod elevate;
#[cfg(target_os = "linux")]
mod host;
mod icon;
mod logs;
mod model;
mod poll;
mod render;
mod service;
mod terminal;
mod tray;
mod wizard;

use std::path::PathBuf;

use dicom_gateway::instance::Scope;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }

    // Internal: this process is the window child spawned by the tray host.
    // Not documented in --help; it is an implementation detail of how the
    // window is made to appear and disappear on Linux.
    let window_child = args.iter().any(|a| a == "--window");

    // Start with the window up rather than only in the tray.
    let start_visible = args.iter().any(|a| a == "--show");
    // Open the New-instance dialog at once; implies a visible window.
    let new_instance = args.iter().any(|a| a == "--new");
    let default_scope = service::default_scope(args.iter().any(|a| a == "--system"));

    let folder = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let folder = std::path::absolute(&folder).unwrap_or(folder);

    // The window child runs under the host's lock, so it must not take one.
    if window_child {
        return run_window(folder, default_scope, new_instance);
    }

    // A second launch in the same folder should raise the first window rather
    // than add a duplicate tray icon.
    let _lock = match single_instance::acquire(&folder) {
        Ok(lock) => lock,
        Err(single_instance::Error::AlreadyRunning) => {
            eprintln!(
                "dicom-gateway-tray is already running for {}.",
                folder.display()
            );
            return Ok(());
        }
        Err(single_instance::Error::Io(e)) => {
            eprintln!("warning: cannot take the single-instance lock: {e}");
            None
        }
    };

    let (tray_tx, tray_rx) = std::sync::mpsc::channel();

    // Try the tray first: if there is none (a bare GNOME session without the
    // AppIndicator extension), fall back to a normal window rather than
    // starting invisibly with no way to be summoned.
    let tray = match tray::spawn(tray::TrayModel::default(), tray_tx) {
        Ok(handle) => Some(handle),
        Err(e) => {
            eprintln!("{e} — running as an ordinary window.");
            None
        }
    };

    // On Linux a window cannot be hidden and shown again in-process — see the
    // module docs on `host` — so the tray runs here and the window is a child
    // process. With no tray there is nothing to host: just show the window.
    #[cfg(target_os = "linux")]
    if let Some(tray) = tray {
        // The host owns the window's lifetime, `--show` included — spawning it
        // here instead would leave the host unaware of a child it did not
        // start, and a later tray click would open a second one.
        host::run(folder, default_scope, tray, tray_rx, start_visible, new_instance);
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    return run_window(folder, default_scope, new_instance);

    // Windows and macOS can genuinely hide and re-show a window, so the tray
    // and the window share one process there.
    #[cfg(not(target_os = "linux"))]
    {
        let start_visible = start_visible || new_instance || tray.is_none();

        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("DICOM Gateway services")
                .with_inner_size([980.0, 620.0])
                .with_visible(start_visible),
            ..Default::default()
        };

        eframe::run_native(
            "dicom-gateway-tray",
            options,
            Box::new(move |cc| {
                Ok(Box::new(app::TrayApp::new(
                    folder,
                    default_scope,
                    cc.egui_ctx.clone(),
                    tray_rx,
                    tray,
                    start_visible,
                    new_instance,
                )))
            }),
        )
    }
}

/// Show the window with no tray attached: closing it exits this process.
fn run_window(folder: PathBuf, scope: Scope, new_instance: bool) -> eframe::Result<()> {
    // Never receives; the window child takes its orders from the user, and the
    // host controls its lifetime by starting and killing the process.
    let (_tx, rx) = std::sync::mpsc::channel();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DICOM Gateway services")
            .with_inner_size([980.0, 620.0]),
        ..Default::default()
    };

    eframe::run_native(
        "dicom-gateway-tray",
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::TrayApp::new(
                folder,
                scope,
                cc.egui_ctx.clone(),
                rx,
                None,
                true,
                new_instance,
            )))
        }),
    )
}

fn print_help() {
    println!(
        "dicom-gateway-tray {} — manage gateway instances from the system tray

USAGE:
    dicom-gateway-tray [FOLDER] [OPTIONS]

ARGS:
    FOLDER            Deployment folder to scan for *.toml (default: working directory)

OPTIONS:
    --show            Open the window immediately instead of starting in the tray
    --system          Default new rows to system scope instead of user scope
    --new             Open the window with the New-instance dialog
    -h, --help        Print this help

ENVIRONMENT:
    DICOM_GATEWAY_TERMINAL   Terminal command used by \"Observe\"; `{{cmd}}` is
                             replaced by the attach command line.",
        env!("CARGO_PKG_VERSION")
    );
}

/// Folder-scoped single-instance lock.
mod single_instance {
    use std::path::Path;

    pub enum Error {
        AlreadyRunning,
        Io(std::io::Error),
    }

    /// Held for the lifetime of the process; dropping it releases the lock.
    pub struct Lock(#[allow(dead_code)] std::fs::File);

    #[cfg(unix)]
    pub fn acquire(folder: &Path) -> Result<Option<Lock>, Error> {
        use std::os::unix::io::AsRawFd;

        let path = folder.join(".dicom-gateway-tray.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(Error::Io)?;

        // flock(2) via the raw syscall keeps this dependency-free; the lock is
        // released by the kernel when the process exits, however it exits.
        const LOCK_EX: i32 = 2;
        const LOCK_NB: i32 = 4;
        unsafe extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }

        // SAFETY: `file` owns a valid descriptor for the duration of the call.
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) };
        if rc == 0 {
            return Ok(Some(Lock(file)));
        }

        // Only EWOULDBLOCK means somebody else holds it. Anything else — a
        // filesystem without flock support (some network mounts), ENOLCK, a
        // signal — must not stop the application from starting.
        let err = std::io::Error::last_os_error();
        match err.kind() {
            std::io::ErrorKind::WouldBlock => Err(Error::AlreadyRunning),
            _ => Err(Error::Io(err)),
        }
    }

    #[cfg(windows)]
    pub fn acquire(folder: &Path) -> Result<Option<Lock>, Error> {
        // Exclusive create-and-hold: a second process cannot open the same file
        // for writing while the first holds it without sharing.
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_NONE: u32 = 0;

        let path = folder.join(".dicom-gateway-tray.lock");
        match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .share_mode(FILE_SHARE_NONE)
            .open(&path)
        {
            Ok(file) => Ok(Some(Lock(file))),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(Error::AlreadyRunning)
            }
            Err(e) => Err(Error::Io(e)),
        }
    }
}
