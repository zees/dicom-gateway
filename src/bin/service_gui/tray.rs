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
//! Tray icon and its menu.
//!
//! Two implementations behind one interface.  On Linux that is `ksni`, a
//! pure-Rust StatusNotifierItem service over D-Bus — the protocol KDE Plasma
//! implements natively and the GNOME AppIndicator extension provides — which
//! avoids a GTK build dependency and never touches the GUI thread, so it
//! composes cleanly with eframe's event loop.

use std::sync::mpsc::Sender;

use super::icon::{self, IconState};

/// What the tray asks the UI thread to do.
///
/// The tray runs on its own thread (a D-Bus task on Linux, the window message
/// pump elsewhere), so everything crosses a channel rather than touching egui
/// state directly.  Sending is only half of it on Windows and macOS: the
/// receiving end is drained from a frame, and a hidden window schedules none —
/// so a command there is followed by an explicit repaint request.
#[derive(Debug, Clone)]
pub enum TrayCommand {
    ShowWindow,
    Start(String),
    Stop(String),
    OpenLog(String),
    Observe(String),
    OpenWebUi(String),
    /// Open the New-instance dialog (plan 47).
    NewInstance,
    Quit,
}

/// A tray-menu entry for one instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayInstance {
    pub name: String,
    /// The service manager reports it as running. Gates Start/Stop.
    pub running: bool,
    pub installed: bool,
    /// Its observe endpoint answers — true for a hand-started instance too.
    /// Gates Observe, and is what the icon and tooltip count.
    pub reachable: bool,
    /// URL of its browser UI, when it has one that will actually start.
    ///
    /// `None` also covers a UI whose configuration will be refused: a tray menu
    /// has nowhere to explain itself, so it offers nothing rather than an entry
    /// that opens a browser onto a port nobody is listening on.
    pub web_url: Option<String>,
}

/// Snapshot the tray renders from — deliberately tiny, so updating it is cheap.
///
/// Compared before every push: on Windows an update rebuilds the menu, and
/// rebuilding it while it is open destroys what the user is pointing at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayModel {
    pub instances: Vec<TrayInstance>,
    pub folder: String,
}

impl TrayModel {
    /// Counts what is actually alive, not what systemd was told about — an
    /// instance started by hand still counts as running.
    fn running_count(&self) -> usize {
        self.instances.iter().filter(|i| i.reachable || i.running).count()
    }

    fn tooltip(&self) -> String {
        if self.instances.is_empty() {
            return format!("DICOM Gateway — no instances in {}", self.folder);
        }
        format!(
            "DICOM Gateway — {}/{} running\n{}",
            self.running_count(),
            self.instances.len(),
            self.folder
        )
    }

    /// Aggregate state the icon is tinted by.
    fn state(&self) -> IconState {
        if self.instances.is_empty() {
            IconState::Empty
        } else if self.running_count() == 0 {
            IconState::Idle
        } else {
            IconState::Running
        }
    }
}

// ── Linux: StatusNotifierItem via ksni ────────────────────────────────────────

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ksni::{
        blocking::{Handle, TrayMethods},
        menu::{StandardItem, SubMenu},
        Icon, MenuItem, ToolTip,
    };

    pub struct GatewayTray {
        model: TrayModel,
        tx: Sender<TrayCommand>,
    }

    impl ksni::Tray for GatewayTray {
        fn id(&self) -> String {
            "dicom-gateway-tray".into()
        }

        fn title(&self) -> String {
            "DICOM Gateway".into()
        }

        // No `icon_name`: a theme name would render as some unrelated system
        // icon (and as a question mark whenever the folder is empty). The
        // pixmap is ours and always resolves.
        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![Icon {
                width: icon::SIZE as i32,
                height: icon::SIZE as i32,
                data: icon::argb32(self.model.state()),
            }]
        }

        fn tool_tip(&self) -> ToolTip {
            ToolTip {
                title: "DICOM Gateway".into(),
                description: self.model.tooltip(),
                icon_pixmap: self.icon_pixmap(),
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self.tx.send(TrayCommand::ShowWindow);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let mut items: Vec<MenuItem<Self>> = vec![
                StandardItem {
                    label: "Show window".into(),
                    activate: Box::new(|t: &mut Self| {
                        let _ = t.tx.send(TrayCommand::ShowWindow);
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "New instance…".into(),
                    activate: Box::new(|t: &mut Self| {
                        let _ = t.tx.send(TrayCommand::NewInstance);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
            ];

            // One submenu per instance, so the common case — start something and
            // glance at its log — never needs the window.
            for inst in &self.model.instances {
                let name = inst.name.clone();
                let (start, stop, log, observe, web) = (
                    name.clone(),
                    name.clone(),
                    name.clone(),
                    name.clone(),
                    name.clone(),
                );
                let has_web = inst.web_url.is_some();

                items.push(
                    SubMenu {
                        label: format!(
                            "{} {}",
                            if inst.reachable || inst.running { "●" } else { "○" },
                            inst.name
                        ),
                        submenu: vec![
                            StandardItem {
                                label: "Start".into(),
                                enabled: inst.installed && !inst.running,
                                activate: Box::new(move |t: &mut Self| {
                                    let _ = t.tx.send(TrayCommand::Start(start.clone()));
                                }),
                                ..Default::default()
                            }
                            .into(),
                            StandardItem {
                                label: "Stop".into(),
                                enabled: inst.running,
                                activate: Box::new(move |t: &mut Self| {
                                    let _ = t.tx.send(TrayCommand::Stop(stop.clone()));
                                }),
                                ..Default::default()
                            }
                            .into(),
                            MenuItem::Separator,
                            StandardItem {
                                label: "Open log".into(),
                                activate: Box::new(move |t: &mut Self| {
                                    let _ = t.tx.send(TrayCommand::OpenLog(log.clone()));
                                }),
                                ..Default::default()
                            }
                            .into(),
                            StandardItem {
                                label: "Observe (TUI)".into(),
                                enabled: inst.reachable,
                                activate: Box::new(move |t: &mut Self| {
                                    let _ = t.tx.send(TrayCommand::Observe(observe.clone()));
                                }),
                                ..Default::default()
                            }
                            .into(),
                            StandardItem {
                                label: "Open web UI".into(),
                                enabled: has_web && (inst.reachable || inst.running),
                                activate: Box::new(move |t: &mut Self| {
                                    let _ = t.tx.send(TrayCommand::OpenWebUi(web.clone()));
                                }),
                                ..Default::default()
                            }
                            .into(),
                        ],
                        ..Default::default()
                    }
                    .into(),
                );
            }

            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: "Quit".into(),
                    activate: Box::new(|t: &mut Self| {
                        let _ = t.tx.send(TrayCommand::Quit);
                    }),
                    ..Default::default()
                }
                .into(),
            );

            items
        }
    }

    pub struct TrayHandle(Handle<GatewayTray>);

    impl TrayHandle {
        pub fn update(&self, model: TrayModel) {
            self.0.update(|tray: &mut GatewayTray| tray.model = model);
        }
    }

    /// Start the tray service.
    ///
    /// Returns `Err` when no StatusNotifierWatcher is on the bus — a bare GNOME
    /// session without the AppIndicator extension, typically.  The caller shows
    /// an ordinary window instead of starting invisibly.
    pub fn spawn(model: TrayModel, tx: Sender<TrayCommand>) -> Result<TrayHandle, String> {
        GatewayTray { model, tx }
            .spawn()
            .map(TrayHandle)
            .map_err(|e| format!("no system tray available: {e}"))
    }
}

// ── Windows / macOS: tray-icon ────────────────────────────────────────────────

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;
    use eframe::egui;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem as TIMenuItem, PredefinedMenuItem, Submenu},
        TrayIcon, TrayIconBuilder,
    };

    /// Maps menu item ids back to commands; the event callback only gets an id.
    type Routes = Arc<Mutex<HashMap<String, TrayCommand>>>;

    /// What the event handlers need to turn a click into a command.
    ///
    /// `set_event_handler` installs a `'static` callback, so this is shared with
    /// the handlers rather than owned by the handle.
    struct Dispatch {
        routes: Routes,
        /// `Sender` is `Send` but not `Sync`, and the handlers must be both.
        tx: Mutex<Sender<TrayCommand>>,
        /// Set once eframe has built it — the tray is created before the window.
        ctx: OnceLock<egui::Context>,
    }

    impl Dispatch {
        /// Hand a command to the UI thread *and* wake it up to take it.
        ///
        /// The wake is the whole point.  Clicks arrive on the window message
        /// pump, which is not the same thing as an egui frame: while the window
        /// is hidden nothing schedules one, so without this the command would
        /// sit in the channel until the next idle poll round — a full
        /// `poll::IDLE_INTERVAL`, 30 seconds, at worst.
        fn send(&self, cmd: TrayCommand) {
            let _ = self
                .tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(cmd);
            if let Some(ctx) = self.ctx.get() {
                ctx.request_repaint();
            }
        }

        fn route(&self, id: &str) -> Option<TrayCommand> {
            self.routes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(id)
                .cloned()
        }
    }

    pub struct TrayHandle {
        icon: TrayIcon,
        dispatch: Arc<Dispatch>,
    }

    impl TrayHandle {
        pub fn update(&self, model: TrayModel) {
            let (menu, routes) = build_menu(&model);
            *self.dispatch.routes.lock().unwrap_or_else(|e| e.into_inner()) = routes;
            self.icon.set_menu(Some(Box::new(menu)));
            let _ = self.icon.set_tooltip(Some(model.tooltip()));
            if let Ok(image) = tray_image(&model) {
                let _ = self.icon.set_icon(Some(image));
            }
        }

        /// Give the tray the egui context, once eframe has created one.
        ///
        /// Until this lands, clicks still queue up correctly but only get looked
        /// at on the next frame somebody else asks for.
        pub fn attach_ctx(&self, ctx: egui::Context) {
            let _ = self.dispatch.ctx.set(ctx);
        }
    }

    fn build_menu(model: &TrayModel) -> (Menu, HashMap<String, TrayCommand>) {
        let menu = Menu::new();
        let mut routes = HashMap::new();

        let show = TIMenuItem::new("Show window", true, None);
        routes.insert(show.id().0.clone(), TrayCommand::ShowWindow);
        let _ = menu.append(&show);
        let new = TIMenuItem::new("New instance…", true, None);
        routes.insert(new.id().0.clone(), TrayCommand::NewInstance);
        let _ = menu.append(&new);
        let _ = menu.append(&PredefinedMenuItem::separator());

        for inst in &model.instances {
            let submenu = Submenu::new(
                format!(
                    "{} {}",
                    if inst.reachable || inst.running { "●" } else { "○" },
                    inst.name
                ),
                true,
            );

            let start = TIMenuItem::new("Start", inst.installed && !inst.running, None);
            routes.insert(start.id().0.clone(), TrayCommand::Start(inst.name.clone()));
            let stop = TIMenuItem::new("Stop", inst.running, None);
            routes.insert(stop.id().0.clone(), TrayCommand::Stop(inst.name.clone()));
            let log = TIMenuItem::new("Open log", true, None);
            routes.insert(log.id().0.clone(), TrayCommand::OpenLog(inst.name.clone()));
            let observe = TIMenuItem::new("Observe (TUI)", inst.reachable, None);
            routes.insert(
                observe.id().0.clone(),
                TrayCommand::Observe(inst.name.clone()),
            );
            let web = TIMenuItem::new(
                "Open web UI",
                // Not gated on the observe endpoint alone: it admits only the
                // config's owner, and the browser UI does not depend on it.
                inst.web_url.is_some() && (inst.reachable || inst.running),
                None,
            );
            routes.insert(
                web.id().0.clone(),
                TrayCommand::OpenWebUi(inst.name.clone()),
            );

            let _ = submenu.append(&start);
            let _ = submenu.append(&stop);
            let _ = submenu.append(&PredefinedMenuItem::separator());
            let _ = submenu.append(&log);
            let _ = submenu.append(&observe);
            let _ = submenu.append(&web);
            let _ = menu.append(&submenu);
        }

        let _ = menu.append(&PredefinedMenuItem::separator());
        let quit = TIMenuItem::new("Quit", true, None);
        routes.insert(quit.id().0.clone(), TrayCommand::Quit);
        let _ = menu.append(&quit);

        (menu, routes)
    }

    fn tray_image(model: &TrayModel) -> Result<tray_icon::Icon, String> {
        tray_icon::Icon::from_rgba(icon::rgba(model.state()), icon::SIZE, icon::SIZE)
            .map_err(|e| format!("cannot build the tray icon: {e}"))
    }

    pub fn spawn(model: TrayModel, tx: Sender<TrayCommand>) -> Result<TrayHandle, String> {
        let (menu, routes) = build_menu(&model);

        let dispatch = Arc::new(Dispatch {
            routes: Arc::new(Mutex::new(routes)),
            tx: Mutex::new(tx),
            ctx: OnceLock::new(),
        });

        // Handlers rather than the crates' global channels: a channel would
        // still have to be drained from somewhere, and the only "somewhere"
        // here is a frame — the very thing that is not happening while the
        // window is hidden.  These run on the thread that pumps the window
        // messages, so they can ask for a frame directly.
        {
            let dispatch = Arc::clone(&dispatch);
            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                if let Some(cmd) = dispatch.route(event.id.as_ref()) {
                    dispatch.send(cmd);
                }
            })));
        }

        // Left-clicking the icon opens the window, as `activate()` does on
        // Linux.  Windows only: on macOS a status item is expected to drop its
        // menu on a left click, which is what the default does.
        #[cfg(target_os = "windows")]
        {
            use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

            let dispatch = Arc::clone(&dispatch);
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                // On the release, so a click that started elsewhere and a
                // press-and-drag do not both count.
                if matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                ) {
                    dispatch.send(TrayCommand::ShowWindow);
                }
            }));
        }

        // Without an icon the tray entry is invisible on Windows and macOS —
        // there is no icon theme to fall back on.
        let builder = TrayIconBuilder::new()
            .with_icon(tray_image(&model)?)
            .with_tooltip(model.tooltip())
            .with_menu(Box::new(menu));

        // Left click is the window, right click is the menu — otherwise the
        // menu would open on top of the window we just asked for.
        #[cfg(target_os = "windows")]
        let builder = builder.with_menu_on_left_click(false);

        let icon = builder
            .build()
            .map_err(|e| format!("no system tray available: {e}"))?;

        Ok(TrayHandle { icon, dispatch })
    }
}

pub use imp::{spawn, TrayHandle};
