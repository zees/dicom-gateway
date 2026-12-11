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
//! Tray host process (Linux).
//!
//! On Linux the tray lives in a process of its own and the window is a **child
//! process**, spawned on demand and exited when closed. That is not a
//! preference — it is the only thing that works:
//!
//! * `winit` cannot hide a window on Wayland at all: `set_visible` is
//!   documented "Not possible on Wayland" and the initial `visible` attribute
//!   is ignored, so a window exists exactly as long as it is not destroyed.
//! * Minimising is a one-way trip there — `set_minimized(false)` is ignored and
//!   `focus_window` is an empty stub — so the tray could never bring it back.
//! * Re-entering `eframe::run_native` is impossible: winit refuses to create a
//!   second event loop in one process (`EventLoopError::RecreationAttempt`).
//!
//! `ksni` needs no GUI event loop of its own — it is a D-Bus service — so this
//! process is a plain command loop. Windows and macOS keep the single-process
//! design, where hiding a window actually works.
//!
//! The window child needs no IPC: everything it displays is derived from the
//! folder, the service manager and the instances' observe sockets, so it simply
//! discovers and polls the same things itself.

use std::{
    path::PathBuf,
    process::Child,
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::Duration,
};

use dicom_gateway::instance::Scope;

use super::{
    discovery, logs,
    model::Instance,
    poll::{Poller, Target, Update},
    service::{self, Verb},
    terminal,
    tray::{TrayCommand, TrayHandle, TrayInstance, TrayModel},
};

/// How long to block for a tray command before servicing poll updates.
const TICK: Duration = Duration::from_millis(200);

pub struct Host {
    folder: PathBuf,
    scope: Scope,
    instances: Vec<Instance>,
    tray: TrayHandle,
    poller: Poller,
    updates: Receiver<Update>,
    /// The window process, while one is running.
    window: Option<Child>,
}

impl Host {
    pub fn new(folder: PathBuf, scope: Scope, tray: TrayHandle, updates: Receiver<Update>, poller: Poller) -> Self {
        let (instances, _) = discovery::scan(&folder, scope);
        let host = Self {
            folder,
            scope,
            instances,
            tray,
            poller,
            updates,
            window: None,
        };
        host.publish_targets();
        host.refresh_tray();
        host
    }

    fn publish_targets(&self) {
        self.poller.set_targets(
            self.instances
                .iter()
                .map(|i| Target {
                    name: i.name.clone(),
                    config: i.config.clone(),
                    scope: i.scope,
                })
                .collect(),
        );
    }

    fn refresh_tray(&self) {
        self.tray.update(TrayModel {
            folder: self.folder.display().to_string(),
            instances: self
                .instances
                .iter()
                .map(|i| TrayInstance {
                    name: i.name.clone(),
                    running: i.is_running(),
                    installed: i.is_installed(),
                    reachable: i.is_reachable(),
                    // A UI that will refuse to start offers no menu entry: the
                    // window has room to explain why, a tray menu does not.
                    web_url: i
                        .admin
                        .as_ref()
                        .filter(|link| link.refusal.is_none())
                        .map(|link| link.url.clone()),
                })
                .collect(),
        });
    }

    fn drain_updates(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.updates.try_recv() {
            if let Some(inst) = self.instances.iter_mut().find(|i| i.name == update.name) {
                inst.status = update.status.ok();
                inst.live = update.live;
                changed = true;
            }
        }
        changed
    }

    fn config_of(&self, name: &str) -> Option<PathBuf> {
        self.instances
            .iter()
            .find(|i| i.name == name)
            .map(|i| i.config.clone())
    }

    /// Bring up the window, or do nothing if one is already open.
    ///
    /// A second window would poll and act independently, which is confusing
    /// rather than useful.
    ///
    /// `new_instance` opens the window with the New-instance dialog up. A
    /// window that is already open has no channel to be told so; it offers the
    /// same dialog from its own header.
    fn show_window(&mut self, new_instance: bool) {
        if let Some(child) = &mut self.window {
            match child.try_wait() {
                Ok(None) => return, // still running
                _ => self.window = None,
            }
        }

        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("cannot locate this executable to open a window: {e}");
                return;
            }
        };

        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--window").arg(&self.folder);
        if self.scope == Scope::System {
            cmd.arg("--system");
        }
        if new_instance {
            cmd.arg("--new");
        }
        die_with_parent(&mut cmd);

        match cmd.spawn() {
            Ok(child) => {
                self.window = Some(child);
                // The window polls actively; back off so the two processes do
                // not both spawn a status query per instance every 2 seconds.
                self.poller.set_active(false);
            }
            Err(e) => eprintln!("cannot open the window: {e}"),
        }
    }

    /// Reap the window child once the user closes it.
    ///
    /// The poller stays idle: with the window gone, only the tray icon shows
    /// the state, and that is what the idle cadence is for.
    fn reap_window(&mut self) {
        if let Some(child) = &mut self.window
            && matches!(child.try_wait(), Ok(Some(_)) | Err(_))
        {
            self.window = None;
            self.poller.set_active(false);
        }
    }

    fn act(&self, name: &str, verb: Verb) {
        let Some(config) = self.config_of(name) else { return };
        let scope = self.scope;
        let label = verb.label();
        let instance = name.to_string();

        std::thread::spawn(move || {
            let outcome = service::run(verb, scope, &config);
            if !outcome.ok && !outcome.cancelled {
                eprintln!(
                    "{instance}: {label} failed: {}",
                    if outcome.output.is_empty() { "no output".into() } else { outcome.output }
                );
            }
        });
        self.poller.poke();
    }

    fn open_log(&self, name: &str) {
        let Some(config) = self.config_of(name) else { return };
        // No window means no built-in viewer, so hand it to the desktop.
        match logs::newest(&config).and_then(|path| logs::open_external(&path)) {
            Ok(()) => {}
            Err(e) => eprintln!("{name}: {e}"),
        }
    }

    fn observe(&self, name: &str) {
        let Some(config) = self.config_of(name) else { return };
        if let Err(e) = terminal::open_attach(&config) {
            eprintln!("{name}: {e}");
        }
    }

    fn open_web_ui(&self, name: &str) {
        let Some(url) = self
            .instances
            .iter()
            .find(|i| i.name == name)
            .and_then(|i| i.admin.as_ref())
            .map(|link| link.url.clone())
        else {
            return;
        };
        if let Err(e) = opener::open_browser(&url) {
            eprintln!("{name}: cannot open {url}: {e}");
        }
    }

    /// Run until the tray's Quit is chosen.
    pub fn run(mut self, commands: Receiver<TrayCommand>, start_visible: bool, new_instance: bool) {
        if start_visible || new_instance {
            self.show_window(new_instance);
        }

        loop {
            match commands.recv_timeout(TICK) {
                Ok(TrayCommand::ShowWindow) => self.show_window(false),
                Ok(TrayCommand::NewInstance) => self.show_window(true),
                Ok(TrayCommand::Start(name)) => self.act(&name, Verb::Start),
                Ok(TrayCommand::Stop(name)) => self.act(&name, Verb::Stop),
                Ok(TrayCommand::OpenLog(name)) => self.open_log(&name),
                Ok(TrayCommand::Observe(name)) => self.observe(&name),
                Ok(TrayCommand::OpenWebUi(name)) => self.open_web_ui(&name),
                Ok(TrayCommand::Quit) => break,
                Err(RecvTimeoutError::Timeout) => {}
                // The tray service is gone; without it this process has no UI.
                Err(RecvTimeoutError::Disconnected) => break,
            }

            self.reap_window();
            if self.drain_updates() {
                self.refresh_tray();
            }
        }

        // Take the window down with the tray, so Quit really quits.
        if let Some(mut child) = self.window.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Ask the kernel to signal the child when this process dies.
///
/// The orderly Quit path kills the window explicitly, but a host that is killed
/// outright — logout, `pkill`, a crash — would otherwise leave a window behind
/// with no tray to close it from.
fn die_with_parent(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;

    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGTERM: i32 = 15;
    unsafe extern "C" {
        fn prctl(option: i32, arg2: libc_ulong, ...) -> i32;
    }
    #[allow(non_camel_case_types)]
    type libc_ulong = u64;

    // SAFETY: runs in the forked child between fork and exec. `prctl` is
    // async-signal-safe, which is the requirement for `pre_exec`.
    unsafe {
        cmd.pre_exec(|| {
            prctl(PR_SET_PDEATHSIG, SIGTERM as libc_ulong);
            Ok(())
        });
    }
}

/// Entry point for the Linux tray host.
pub fn run(
    folder: PathBuf,
    scope: Scope,
    tray: TrayHandle,
    commands: Receiver<TrayCommand>,
    start_visible: bool,
    new_instance: bool,
) {
    let (tx, updates) = std::sync::mpsc::channel();
    // Nothing to repaint here: this process has no window of its own.  The
    // window child, when there is one, does its own active polling — so this
    // host is only ever the idle poller unless it starts with a window up.
    let poller = Poller::spawn(tx, || {}, start_visible);
    Host::new(folder, scope, tray, updates, poller).run(commands, start_visible, new_instance);
}
