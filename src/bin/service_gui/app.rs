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
//! Tray application state and the egui window.

use std::{
    path::PathBuf,
    sync::mpsc::{Receiver, Sender},
    time::{Duration, Instant},
};

use dicom_gateway::instance::{RunState, Scope};
use eframe::egui;

use super::{
    autostart,
    cert::{self, CertDialog, CertTarget},
    discovery, logs,
    model::{Instance, Message},
    poll::{Poller, Target, Update},
    service::{self, Verb},
    terminal,
    tray::{TrayCommand, TrayHandle, TrayInstance, TrayModel},
};

/// How long an action result stays on the row before fading out.
const MESSAGE_TTL: Duration = Duration::from_secs(20);

pub struct TrayApp {
    folder: PathBuf,
    /// Scope a row starts in when the folder is rescanned and something new
    /// turns up — the per-row choice is preserved separately.
    default_scope: Scope,
    instances: Vec<Instance>,
    scan_error: Option<String>,
    conflicts: Vec<(u16, Vec<String>)>,

    /// Whether this tray starts at login for this folder.  Cached because the
    /// UI asks every frame and the answer lives in the registry or on disk.
    autostart: bool,
    autostart_error: Option<String>,

    poller: Poller,
    updates: Receiver<Update>,
    actions_tx: Sender<ActionResult>,
    actions: Receiver<ActionResult>,

    tray: Option<TrayHandle>,
    /// Last model pushed to the tray, so an unchanged one is not pushed again.
    last_tray: Option<TrayModel>,
    tray_rx: Receiver<TrayCommand>,
    /// `None` when there is no system tray: the window then behaves like an
    /// ordinary application and closing it exits.
    tray_available: bool,
    explained_hide: bool,

    viewer: Option<LogViewer>,
    cert_dialog: Option<CertDialog>,
    visible: bool,
    quitting: bool,
}

pub struct LogViewer {
    pub instance: String,
    pub path: PathBuf,
    pub text: String,
    pub follow: bool,
    pub filter: String,
    pub last_reload: Instant,
    pub error: Option<String>,
}

pub struct ActionResult {
    pub instance: String,
    pub verb: Verb,
    pub ok: bool,
    pub cancelled: bool,
    pub output: String,
    pub command: String,
}

impl TrayApp {
    pub fn new(
        folder: PathBuf,
        default_scope: Scope,
        ctx: egui::Context,
        tray_rx: Receiver<TrayCommand>,
        tray: Option<TrayHandle>,
        start_visible: bool,
    ) -> Self {
        let (instances, scan_error) = discovery::scan(&folder, default_scope);
        let conflicts = discovery::port_conflicts(&instances);

        let (tx, updates) = std::sync::mpsc::channel();
        let repaint_ctx = ctx.clone();
        let poller = Poller::spawn(tx, move || repaint_ctx.request_repaint(), start_visible);
        let tray_available = tray.is_some();

        // The tray's click handlers run on the window message pump, not inside
        // a frame; the context is how they ask for one.  Linux keeps the tray
        // in a separate process, so there is never a handle here to give it to.
        #[cfg(not(target_os = "linux"))]
        if let Some(tray) = &tray {
            tray.attach_ctx(ctx.clone());
        }

        let (actions_tx, actions) = std::sync::mpsc::channel();

        let app = Self {
            autostart: autostart::is_enabled(&folder),
            autostart_error: None,
            folder,
            default_scope,
            instances,
            scan_error,
            conflicts,
            poller,
            updates,
            actions_tx,
            actions,
            tray,
            last_tray: None,
            tray_rx,
            tray_available,
            explained_hide: false,
            viewer: None,
            cert_dialog: None,
            visible: start_visible,
            quitting: false,
        };
        app.publish_targets();
        app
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

    fn rescan(&mut self) {
        // Preserve the per-row scope choice across a rescan; it is an operator
        // decision, not a property of the file.
        let scopes: Vec<(String, Scope)> = self
            .instances
            .iter()
            .map(|i| (i.name.clone(), i.scope))
            .collect();

        let (mut instances, scan_error) = discovery::scan(&self.folder, self.default_scope);
        for inst in &mut instances {
            if let Some((_, scope)) = scopes.iter().find(|(n, _)| n == &inst.name) {
                inst.scope = *scope;
            }
        }

        self.conflicts = discovery::port_conflicts(&instances);
        self.instances = instances;
        self.scan_error = scan_error;
        self.publish_targets();
    }

    fn drain_updates(&mut self) {
        while let Ok(update) = self.updates.try_recv() {
            let Some(inst) = self.instances.iter_mut().find(|i| i.name == update.name) else {
                continue;
            };
            match update.status {
                Ok(status) => {
                    inst.status = Some(status);
                    inst.live = update.live;
                }
                Err(e) => {
                    inst.status = None;
                    inst.live = None;
                    inst.message = Some(Message::err(e));
                }
            }
        }
    }

    fn drain_actions(&mut self) {
        // Something was just asked to come up on its own, and the tray is what
        // watches it — so the tray follows along.  Only ever on the way on:
        // clearing the tray's own checkbox has to stick, and dropping an
        // instance's autostart says nothing about whether you still want the
        // tray at login.
        let mut follow_autostart = false;
        let mut acted = false;

        while let Ok(result) = self.actions.try_recv() {
            acted = true;
            follow_autostart |= result.ok && matches!(result.verb, Verb::Install | Verb::Enable);

            let Some(inst) = self.instances.iter_mut().find(|i| i.name == result.instance) else {
                continue;
            };
            inst.busy = None;
            inst.message = Some(if result.cancelled {
                Message::err(result.output)
            } else if result.ok {
                Message::ok(if result.output.is_empty() {
                    format!("{} succeeded", result.verb.label())
                } else {
                    result.output
                })
            } else {
                Message::err(format!(
                    "{} failed: {}\n$ {}",
                    result.verb.label(),
                    if result.output.is_empty() {
                        "no output".into()
                    } else {
                        result.output
                    },
                    result.command
                ))
            });
        }

        if follow_autostart && !self.autostart && autostart::SUPPORTED {
            self.set_autostart(true);
        }

        // Only when an action actually landed, and never merely because a
        // frame was drawn.  This runs on every frame, and a frame is exactly
        // what a finished poll round asks for — so an unconditional poke here
        // closes a feedback loop with the poller's own repaint, and the poll
        // thread never reaches its sleep at all: round, repaint, frame, poke,
        // round, as fast as the machine allows.
        if acted {
            // Whatever changed, re-read the real state rather than guessing it.
            self.poller.poke();
        }
    }

    /// Register or unregister this tray for login, and remember which it is.
    pub fn set_autostart(&mut self, on: bool) {
        match autostart::set(&self.folder, on) {
            Ok(()) => {
                self.autostart = on;
                self.autostart_error = None;
            }
            // Leave the cached flag alone: it still describes reality, so the
            // checkbox snaps back to what is actually registered.
            Err(e) => self.autostart_error = Some(format!("Start at login: {e}")),
        }
    }

    pub fn autostart_enabled(&self) -> bool {
        self.autostart
    }

    pub fn autostart_error(&self) -> Option<&str> {
        self.autostart_error.as_deref()
    }

    fn drain_tray(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            match cmd {
                TrayCommand::ShowWindow => self.show_window(ctx),
                TrayCommand::Start(name) => self.act(&name, Verb::Start),
                TrayCommand::Stop(name) => self.act(&name, Verb::Stop),
                TrayCommand::OpenLog(name) => self.open_log(&name),
                TrayCommand::Observe(name) => self.observe(&name),
                TrayCommand::OpenWebUi(name) => self.open_web_ui(&name),
                TrayCommand::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.visible = true;
        self.poller.set_active(true);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.visible = false;
        self.poller.set_active(false);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn refresh_tray(&mut self) {
        if self.tray.is_none() {
            return;
        }

        let model = TrayModel {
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
        };

        // Only when something actually changed.  This runs every frame, and on
        // Windows an update swaps in a newly built menu: doing that while the
        // context menu is open destroys the menu under the pointer, so it
        // vanishes the moment a mouse move wakes the next frame.
        if self.last_tray.as_ref() == Some(&model) {
            return;
        }

        if let Some(tray) = &self.tray {
            tray.update(model.clone());
        }
        self.last_tray = Some(model);
    }

    /// Run a verb on a worker thread so the UI never blocks on an elevation
    /// prompt or a slow systemd transaction.
    fn act(&mut self, name: &str, verb: Verb) {
        let Some(inst) = self.instances.iter_mut().find(|i| i.name == name) else {
            return;
        };
        if inst.busy.is_some() {
            return;
        }
        inst.busy = Some(verb.label());
        inst.message = None;

        let (config, scope, instance) = (inst.config.clone(), inst.scope, inst.name.clone());
        let tx = self.actions_tx.clone();

        std::thread::spawn(move || {
            let outcome = service::run(verb, scope, &config);
            let _ = tx.send(ActionResult {
                instance,
                verb,
                ok: outcome.ok,
                cancelled: outcome.cancelled,
                output: outcome.output,
                command: outcome.command,
            });
        });
    }

    fn open_log(&mut self, name: &str) {
        let Some(inst) = self.instances.iter().find(|i| i.name == name) else {
            return;
        };
        let config = inst.config.clone();
        let instance = inst.name.clone();

        match logs::newest(&config) {
            Ok(path) => {
                let text = logs::tail(&path);
                self.viewer = Some(LogViewer {
                    instance,
                    path,
                    text: text.clone().unwrap_or_default(),
                    follow: true,
                    filter: String::new(),
                    last_reload: Instant::now(),
                    error: text.err(),
                });
            }
            Err(e) => {
                if let Some(inst) = self.instances.iter_mut().find(|i| i.name == name) {
                    inst.message = Some(Message::err(e));
                }
            }
        }
    }

    fn observe(&mut self, name: &str) {
        let Some(inst) = self.instances.iter().find(|i| i.name == name) else {
            return;
        };
        let config = inst.config.clone();
        if let Err(e) = terminal::open_attach(&config)
            && let Some(inst) = self.instances.iter_mut().find(|i| i.name == name)
        {
            inst.message = Some(Message::err(e));
        }
    }

    fn open_web_ui(&mut self, name: &str) {
        let Some(url) = self
            .instances
            .iter()
            .find(|i| i.name == name)
            .and_then(|i| i.admin.as_ref())
            .map(|link| link.url.clone())
        else {
            return;
        };
        if let Err(e) = opener::open_browser(&url)
            && let Some(inst) = self.instances.iter_mut().find(|i| i.name == name)
        {
            inst.message = Some(Message::err(format!("cannot open {url}: {e}")));
        }
    }
}

// ── egui ──────────────────────────────────────────────────────────────────────

impl eframe::App for TrayApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        self.drain_updates();
        self.drain_actions();
        self.drain_tray(&ctx);
        self.refresh_tray();

        // Closing the window hides it; only the tray's Quit really exits. With
        // no tray to restore it from, closing must mean closing.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.tray_available {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(&ctx);
            self.explained_hide = true;
        }

        for inst in &mut self.instances {
            if inst
                .message
                .as_ref()
                .is_some_and(|m| m.at.elapsed() > MESSAGE_TTL)
            {
                inst.message = None;
            }
        }

        super::render::window(self, ui);
        self.show_cert_dialog(&ctx);

        // A transient state (starting/stopping) needs a follow-up frame to
        // settle; otherwise repaint on the poll thread's schedule.
        if self
            .instances
            .iter()
            .any(|i| i.state().is_transient() || i.busy.is_some())
        {
            ctx.request_repaint_after(Duration::from_millis(500));
        } else if self.visible {
            ctx.request_repaint_after(Duration::from_secs(2));
        }
    }
}

// ── Accessors used by the render module ───────────────────────────────────────

impl TrayApp {
    pub fn folder(&self) -> &std::path::Path {
        &self.folder
    }

    pub fn instances(&self) -> &[Instance] {
        &self.instances
    }

    pub fn scan_error(&self) -> Option<&str> {
        self.scan_error.as_deref()
    }

    pub fn conflicts(&self) -> &[(u16, Vec<String>)] {
        &self.conflicts
    }

    pub fn viewer_mut(&mut self) -> Option<&mut LogViewer> {
        self.viewer.as_mut()
    }

    pub fn close_viewer(&mut self) {
        self.viewer = None;
    }

    pub fn explained_hide(&self) -> bool {
        self.explained_hide
    }

    pub fn dismiss_hide_notice(&mut self) {
        self.explained_hide = false;
    }

    pub fn on_refresh(&mut self) {
        self.rescan();
    }

    pub fn on_action(&mut self, name: &str, verb: Verb) {
        self.act(name, verb);
    }

    pub fn on_open_log(&mut self, name: &str) {
        self.open_log(name);
    }

    pub fn on_observe(&mut self, name: &str) {
        self.observe(name);
    }

    pub fn on_open_web_ui(&mut self, name: &str) {
        self.open_web_ui(name);
    }

    pub fn on_open_cert(&mut self, name: &str, target: CertTarget) {
        let Some(inst) = self.instances.iter().find(|i| i.name == name) else { return };
        match cert::open(name, &inst.config, target) {
            Ok(dialog) => self.cert_dialog = Some(dialog),
            Err(e) => self.note(name, Message::err(e)),
        }
    }

    fn show_cert_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.cert_dialog.as_mut() else { return };
        let Some(outcome) = cert::show(ctx, dialog) else { return };
        let name = dialog.instance.clone();
        self.cert_dialog = None;
        match outcome {
            cert::Outcome::Close => {}
            cert::Outcome::Done(Ok(text)) => self.note(&name, Message::ok(text)),
            cert::Outcome::Done(Err(e)) => self.note(&name, Message::err(e)),
        }
    }

    pub fn set_scope(&mut self, name: &str, scope: Scope) {
        if let Some(inst) = self.instances.iter_mut().find(|i| i.name == name) {
            inst.scope = scope;
            inst.status = None;
            inst.live = None;
        }
        self.publish_targets();
    }

    pub fn note(&mut self, name: &str, message: Message) {
        if let Some(inst) = self.instances.iter_mut().find(|i| i.name == name) {
            inst.message = Some(message);
        }
    }

    pub fn reload_viewer(&mut self) {
        let Some(viewer) = &mut self.viewer else { return };
        match logs::tail(&viewer.path) {
            Ok(text) => {
                viewer.text = text;
                viewer.error = None;
            }
            Err(e) => viewer.error = Some(e),
        }
        viewer.last_reload = Instant::now();
    }
}

/// Colour for a run state, kept in one place so the dot, the label and the tray
/// never disagree.
pub fn state_color(state: RunState) -> egui::Color32 {
    match state {
        RunState::Running => egui::Color32::from_rgb(60, 170, 90),
        RunState::Failed => egui::Color32::from_rgb(200, 70, 70),
        RunState::StartPending | RunState::StopPending => egui::Color32::from_rgb(220, 160, 60),
        RunState::Stopped => egui::Color32::GRAY,
        RunState::NotInstalled => egui::Color32::DARK_GRAY,
    }
}
