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
//! The instance table and the built-in log viewer.

use std::time::Duration;

use dicom_gateway::instance::Scope;
use eframe::egui;

use super::{
    app::{state_color, TrayApp},
    autostart,
    cert::CertTarget,
    logs,
    model::Message,
    service::{self, Verb},
};

/// One deferred UI action, so the table can be rendered from `&TrayApp` and
/// mutated afterwards.
enum Intent {
    Action(String, Verb),
    OpenLog(String),
    OpenLogFolder(String),
    Observe(String),
    OpenWebUi(String),
    /// Open a listener's address in the browser; the name is where an error goes.
    OpenUrl(String, String),
    EditConfig(String),
    Certificate(String, CertTarget),
    SetScope(String, Scope),
    Prune(String),
    Refresh,
    NewInstance,
    DismissHideNotice,
    ToggleAutostart(String, bool),
    SetTrayAutostart(bool),
}

pub fn window(app: &mut TrayApp, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let mut intents: Vec<Intent> = Vec::new();

    egui::Panel::top("tray-header").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.heading("DICOM Gateway instances");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("⟳ Refresh").clicked() {
                    intents.push(Intent::Refresh);
                }
                if ui
                    .button("New instance…")
                    .on_hover_text(
                        "Create a configuration from a few answers, start it and                          open its web UI",
                    )
                    .clicked()
                {
                    intents.push(Intent::NewInstance);
                }

                if autostart::SUPPORTED {
                    let mut on = app.autostart_enabled();
                    if ui
                        .checkbox(&mut on, "Start at login")
                        .on_hover_text(
                            "Start this tray when you log in, watching this folder. \
                             Switches itself on when an instance is installed or \
                             given autostart; clearing it here stays cleared.",
                        )
                        .changed()
                    {
                        intents.push(Intent::SetTrayAutostart(on));
                    }
                }
            });
        });
        ui.label(
            egui::RichText::new(app.folder().display().to_string())
                .monospace()
                .weak(),
        );
        ui.add_space(4.0);
    });

    egui::CentralPanel::default().show(ui, |ui| {
        if app.explained_hide() {
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Closing hides this window. The tray icon keeps everything running — click it to bring the window back, or use Quit to exit.");
                    if ui.button("Got it").clicked() {
                        intents.push(Intent::DismissHideNotice);
                    }
                });
            });
            ui.add_space(4.0);
        }

        // An empty folder is where the New-instance wizard matters most, so
        // it gets the space instead of a one-line "nothing here".
        if app.instances().is_empty() && app.folder().is_dir() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.heading("No gateway instances here yet");
                ui.add_space(6.0);
                ui.label(
                    "Answer a few questions (role, name, ports, where to store data)                      and the tray writes the configuration, starts it as a service                      and opens its web UI, where everything else is configured.",
                );
                ui.add_space(12.0);
                if ui
                    .add(egui::Button::new(egui::RichText::new("Create the first instance…").heading()))
                    .clicked()
                {
                    intents.push(Intent::NewInstance);
                }
            });
        } else if let Some(err) = app.scan_error() {
            ui.colored_label(egui::Color32::from_rgb(200, 120, 60), err);
        }

        if let Some(err) = app.autostart_error() {
            ui.colored_label(egui::Color32::from_rgb(200, 120, 60), err);
        }

        for (port, names) in app.conflicts() {
            ui.colored_label(
                egui::Color32::from_rgb(200, 120, 60),
                format!(
                    "⚠ Port {port} is claimed by {} — only one can bind it.",
                    names.join(" and ")
                ),
            );
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            for inst in app.instances() {
                instance_row(ui, inst, &mut intents);
                ui.separator();
            }
        });
    });

    log_viewer(app, &ctx);

    // Apply everything the table asked for, now that the borrow is released.
    for intent in intents {
        match intent {
            Intent::Refresh => app.on_refresh(),
            Intent::NewInstance => app.on_new_instance(),
            Intent::DismissHideNotice => app.dismiss_hide_notice(),
            Intent::ToggleAutostart(name, enable) => app.on_action(
                &name,
                if enable { Verb::Enable } else { Verb::Disable },
            ),
            Intent::SetTrayAutostart(on) => app.set_autostart(on),
            Intent::Action(name, verb) => app.on_action(&name, verb),
            Intent::OpenLog(name) => app.on_open_log(&name),
            Intent::Observe(name) => app.on_observe(&name),
            Intent::OpenWebUi(name) => app.on_open_web_ui(&name),
            Intent::OpenUrl(name, url) => {
                if let Err(e) = opener::open_browser(&url) {
                    app.note(&name, Message::err(format!("cannot open {url}: {e}")));
                }
            }
            Intent::OpenLogFolder(name) => {
                if let Some(inst) = app.instances().iter().find(|i| i.name == name) {
                    let dir = logs::dir_for(&inst.config);
                    if let Err(e) = logs::open_external(&dir) {
                        app.note(&name, Message::err(e));
                    }
                }
            }
            Intent::EditConfig(name) => {
                if let Some(inst) = app.instances().iter().find(|i| i.name == name) {
                    let config = inst.config.clone();
                    if let Err(e) = super::service::open_config_file(&config) {
                        app.note(&name, Message::err(e));
                    }
                }
            }
            Intent::Certificate(name, target) => app.on_open_cert(&name, target),
            Intent::SetScope(name, scope) => app.set_scope(&name, scope),
            Intent::Prune(name) => {
                if let Some(inst) = app.instances().iter().find(|i| i.name == name) {
                    let config = inst.config.clone();
                    let msg = match logs::prune(&config, 30) {
                        Ok(0) => Message::ok("No log files older than 30 days."),
                        Ok(n) => Message::ok(format!("Removed {n} log file(s) older than 30 days.")),
                        Err(e) => Message::err(e),
                    };
                    app.note(&name, msg);
                }
            }
        }
    }
}

/// A filled circle the size of the current text, vertically centred on it.
fn status_dot(ui: &mut egui::Ui, color: egui::Color32) {
    let diameter = ui.text_style_height(&egui::TextStyle::Body) * 0.55;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(diameter, ui.text_style_height(&egui::TextStyle::Body)),
        egui::Sense::hover(),
    );
    ui.painter()
        .circle_filled(rect.center(), diameter / 2.0, color);
}

/// One listener: its kind, its address (selectable, and a link when a browser
/// can open it) and a button that puts the address on the clipboard.
fn endpoint_line(
    ui: &mut egui::Ui,
    instance: &str,
    endpoint: &super::model::Endpoint,
    intents: &mut Vec<Intent>,
) {
    const WARN: egui::Color32 = egui::Color32::from_rgb(200, 120, 60);

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("{:<8}", endpoint.label))
                .weak()
                .monospace(),
        );

        let text = egui::RichText::new(&endpoint.address).monospace();
        let text = if endpoint.refused { text.color(WARN) } else { text };
        let address = if endpoint.browsable {
            let link = ui.add(egui::Link::new(text));
            if link.clicked() {
                intents.push(Intent::OpenUrl(instance.to_string(), endpoint.address.clone()));
            }
            link.on_hover_text(format!("Open {} in the browser", endpoint.address))
        } else {
            ui.add(egui::Label::new(text).selectable(true))
        };
        if let (Some(note), true) = (&endpoint.note, endpoint.refused) {
            let _ = address.on_hover_text(note);
        }

        if ui
            .small_button("Copy")
            .on_hover_text(format!("Copy {} to the clipboard", endpoint.address))
            .clicked()
        {
            ui.ctx().copy_text(endpoint.address.clone());
        }

        // A refusal is a paragraph; inline it would push the row off-screen.
        match (&endpoint.note, endpoint.refused) {
            (Some(reason), true) => {
                ui.label(egui::RichText::new("will not start").small().color(WARN))
                    .on_hover_text(reason);
            }
            (Some(note), false) => {
                ui.label(egui::RichText::new(note).small().weak());
            }
            (None, _) => {}
        }
    });
}

fn instance_row(ui: &mut egui::Ui, inst: &super::model::Instance, intents: &mut Vec<Intent>) {
    let broken = inst.config_error.is_some();

    ui.horizontal(|ui| {
        // Status dot, painted rather than typed: egui bundles only a small
        // glyph subset, and the one icon font that maps U+25CF renders it as a
        // box. This is the row's most important signal — it does not get to
        // depend on font coverage.
        status_dot(ui, state_color(inst.effective_state()));

        let name = egui::RichText::new(&inst.name).strong();
        let name = if broken { name.weak() } else { name };
        ui.label(name);

        // What it is doing, right beside what it is.
        ui.label(
            egui::RichText::new(match inst.busy {
                Some(verb) => format!("{verb}…"),
                None => inst.state_label(),
            })
            .color(state_color(inst.effective_state())),
        );

        if inst.is_unmanaged() {
            ui.label(egui::RichText::new("· install to manage it").weak())
                .on_hover_text(
                    "This instance was started outside the service manager, so \
                     Start and Stop do not apply to it.",
                );
        }

        if let Some(err) = &inst.config_error {
            ui.colored_label(egui::Color32::from_rgb(200, 70, 70), "· config error")
                .on_hover_text(err);
        }
    });

    // Actions, left-aligned under the name so they stay put as the window
    // resizes and as buttons come and go with the instance's state.
    ui.horizontal_wrapped(|ui| {
        ui.add_space(20.0);
        let busy = inst.busy.is_some();

        // Scope is fixed while installed: changing it means uninstall then
        // reinstall, which the operator should ask for explicitly.  A
        // platform with only one scope has nothing to choose, so the row
        // drops the control rather than showing one that cannot move.
        if service::SCOPES.len() > 1 {
            let mut scope = inst.scope;
            ui.add_enabled_ui(!inst.is_installed(), |ui| {
                egui::ComboBox::from_id_salt(format!("scope-{}", inst.name))
                    .selected_text(scope.as_str())
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        for option in service::SCOPES {
                            ui.selectable_value(&mut scope, *option, option.as_str());
                        }
                    });
            })
            .response
            .on_disabled_hover_text("Uninstall first to change scope");
            if scope != inst.scope {
                intents.push(Intent::SetScope(inst.name.clone(), scope));
            }
        }

        if inst.is_installed() {
            if inst.is_running() {
                if ui.add_enabled(!busy, egui::Button::new("⏹ Stop")).clicked() {
                    intents.push(Intent::Action(inst.name.clone(), Verb::Stop));
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("⟳ Restart"))
                    .on_hover_text("Stop and start again — picks up config changes")
                    .clicked()
                {
                    intents.push(Intent::Action(inst.name.clone(), Verb::Restart));
                }
            } else if ui.add_enabled(!busy, egui::Button::new("▶ Start")).clicked() {
                intents.push(Intent::Action(inst.name.clone(), Verb::Start));
            }
            if ui
                .add_enabled(!busy, egui::Button::new("🗑 Uninstall"))
                .clicked()
            {
                intents.push(Intent::Action(inst.name.clone(), Verb::Uninstall));
            }
        } else if ui
            .add_enabled(!busy && !broken, egui::Button::new("Install"))
            .on_hover_text("Install, enable at boot and start")
            .clicked()
        {
            intents.push(Intent::Action(inst.name.clone(), Verb::Install));
        }

        // Gated on the observe endpoint answering, not on service state:
        // a hand-started instance is attachable and a service with
        // `[observe] enabled = false` is not.
        let observe = ui
            .add_enabled(inst.is_reachable(), egui::Button::new("🖵 Observe"))
            .on_hover_text("Attach the terminal UI to this running instance");
        let observe = if inst.is_reachable() {
            observe
        } else {
            observe.on_disabled_hover_text(if inst.is_running() {
                "Running, but its observe endpoint is not answering — \
                 check [observe] enabled in this configuration."
            } else {
                "Nothing is listening: start the instance first."
            })
        };
        if observe.clicked() {
            intents.push(Intent::Observe(inst.name.clone()));
        }

        // Gated on the admin listener rather than the observe one, and a
        // refusal is spelled out here rather than left in the instance's
        // log — which is not where someone wondering "why is there no web
        // UI" thinks to look. A running service counts even when its observe
        // endpoint does not answer: that pipe admits only the config's owner,
        // and the browser UI does not depend on it.
        let alive = inst.is_reachable() || inst.is_running();
        let web_blocked = match (inst.admin.as_ref(), alive) {
            (None, _) => Some(
                "This instance has no browser UI: set [admin] enabled = true \
                 in its configuration."
                    .to_string(),
            ),
            (Some(link), _) if link.refusal.is_some() => link.refusal.clone(),
            (Some(_), false) => {
                Some("Nothing is listening: start the instance first.".to_string())
            }
            (Some(_), true) => None,
        };
        let web = ui.add_enabled(
            web_blocked.is_none(),
            egui::Button::new("Web UI"),
        );
        let web = match (&web_blocked, inst.admin.as_ref()) {
            (Some(reason), _) => web.on_disabled_hover_text(reason),
            (None, Some(link)) => {
                web.on_hover_text(format!("Open {} in the browser", link.url))
            }
            (None, None) => web,
        };
        if web.clicked() {
            intents.push(Intent::OpenWebUi(inst.name.clone()));
        }

        if ui
            .button("📄 Log")
            .on_hover_text("Open the newest log file in the built-in viewer")
            .clicked()
        {
            intents.push(Intent::OpenLog(inst.name.clone()));
        }
        if ui
            .button("Logs folder")
            .on_hover_text("Open the folder holding this instance's log files")
            .clicked()
        {
            intents.push(Intent::OpenLogFolder(inst.name.clone()));
        }
        if ui
            .button("Prune >30d")
            .on_hover_text(
                "Delete log files older than 30 days. A running gateway prunes by \
                 itself; use this for stopped instances or when `retain_days = 0`",
            )
            .clicked()
        {
            intents.push(Intent::Prune(inst.name.clone()));
        }

        if ui
            .button("Edit")
            .on_hover_text("Open this configuration file in the default text editor")
            .clicked()
        {
            intents.push(Intent::EditConfig(inst.name.clone()));
        }

        // Works while the instance is stopped, which is the point: the admin
        // UI's own certificate has to exist before there is an admin UI.
        ui.add_enabled_ui(!broken, |ui| {
            ui.menu_button("Certificate", |ui| {
                if ui
                    .button("Frontend listeners…")
                    .on_hover_text("Self-signed pair for DICOM-TLS and HTTPS")
                    .clicked()
                {
                    intents.push(Intent::Certificate(inst.name.clone(), CertTarget::Frontend));
                    ui.close();
                }
                let admin = ui
                    .add_enabled(inst.admin.is_some(), egui::Button::new("Admin UI…"))
                    .on_hover_text("Self-signed pair for the browser admin UI")
                    .on_disabled_hover_text("Set [admin] enabled = true first (Edit)");
                if admin.clicked() {
                    intents.push(Intent::Certificate(inst.name.clone(), CertTarget::Admin));
                    ui.close();
                }
            });
        })
        .response
        .on_disabled_hover_text("Fix the configuration first (Edit)");
    });

    // Details, collapsible so a folder of many instances stays scannable;
    // closed at start, so the window opens on the instance list alone.
    if !broken {
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            ui.vertical(|ui| {
                egui::CollapsingHeader::new("Addresses")
                    .id_salt(format!("addresses-{}", inst.name))
                    .default_open(false)
                    .show(ui, |ui| instance_details(ui, inst, intents));
            });
        });
    }

    if let Some(msg) = &inst.message {
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            let color = if msg.error {
                egui::Color32::from_rgb(200, 70, 70)
            } else {
                egui::Color32::from_rgb(60, 170, 90)
            };
            ui.colored_label(color, &msg.text);
        });
    }
}

/// The body of an instance's collapsible section: where it forwards to, the
/// addresses clients reach it at, and autostart.
fn instance_details(ui: &mut egui::Ui, inst: &super::model::Instance, intents: &mut Vec<Intent>) {
    // The answer to "which instance is on which port" — the one question the
    // embedded UI cannot answer, because it only ever sees itself. Spelled the
    // way another application wants it pasted, one listener per line.
    for endpoint in &inst.endpoints {
        endpoint_line(ui, &inst.name, endpoint, intents);
    }

    // What this instance is. Live counters are left to the web UI.
    ui.horizontal(|ui| {
        if let Some(summary) = &inst.summary {
            ui.label(egui::RichText::new(summary).weak().monospace());
        }

        if let Some(live) = &inst.live {
            ui.label(egui::RichText::new("·").weak());
            ui.label(
                egui::RichText::new(format!("pid {}", live.pid))
                    .weak()
                    .monospace(),
            )
            .on_hover_text(format!("version {}", live.version));
        }

        if inst.is_installed() {
            ui.label(egui::RichText::new("·").weak());
            let mut enabled = inst.is_enabled();
            if ui
                .add_enabled(
                    inst.busy.is_none(),
                    egui::Checkbox::new(&mut enabled, "autostart"),
                )
                .on_hover_text(
                    "Start automatically at boot. Independent of whether it is running now.",
                )
                .changed()
            {
                intents.push(Intent::ToggleAutostart(inst.name.clone(), enabled));
            }
        }
    });
}

/// Built-in tail viewer.
///
/// Preferred over handing `.log` to the desktop: on Windows that file extension
/// usually has no registered handler and the shell pops a chooser, and no
/// external editor follows a live service the way this does.
fn log_viewer(app: &mut TrayApp, ctx: &egui::Context) {
    let mut open = app.viewer_mut().is_some();
    if !open {
        return;
    }

    let mut reload = false;
    let mut open_externally = None;

    let (title, path) = {
        let viewer = app.viewer_mut().expect("checked above");
        (
            format!("{} — {}", viewer.instance, viewer.path.display()),
            viewer.path.clone(),
        )
    };

    egui::Window::new(title)
        .open(&mut open)
        .default_size([900.0, 520.0])
        .show(ctx, |ui| {
            let viewer = app.viewer_mut().expect("checked above");

            ui.horizontal(|ui| {
                ui.checkbox(&mut viewer.follow, "Follow");
                ui.add_space(8.0);
                ui.label("Filter:");
                ui.text_edit_singleline(&mut viewer.filter);
                if ui.button("Reload").clicked() {
                    reload = true;
                }
                if ui.button("Open externally").clicked() {
                    open_externally = Some(path.clone());
                }
            });

            if let Some(err) = &viewer.error {
                ui.colored_label(egui::Color32::from_rgb(200, 70, 70), err);
            }

            ui.separator();

            let filter = viewer.filter.to_ascii_lowercase();
            let body: String = if filter.is_empty() {
                viewer.text.clone()
            } else {
                viewer
                    .text
                    .lines()
                    .filter(|l| l.to_ascii_lowercase().contains(&filter))
                    .collect::<Vec<_>>()
                    .join("\n")
            };

            egui::ScrollArea::both()
                .stick_to_bottom(viewer.follow)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(body).monospace())
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });

            if viewer.follow && viewer.last_reload.elapsed() > Duration::from_secs(1) {
                reload = true;
            }
        });

    if reload {
        app.reload_viewer();
        ctx.request_repaint_after(Duration::from_secs(1));
    }
    if let Some(path) = open_externally
        && let Err(e) = logs::open_external(&path)
        && let Some(viewer) = app.viewer_mut()
    {
        viewer.error = Some(e);
    }
    if !open {
        app.close_viewer();
    }
}

#[cfg(test)]
mod tests {
    /// Glyphs egui's bundled proportional stack (Ubuntu-Light, NotoEmoji,
    /// emoji-icon-font) actually contains.
    ///
    /// egui ships a small subset, and anything outside it renders as a tofu
    /// box — silently, and only on someone else's screen. Every non-ASCII
    /// character this module puts on screen must appear here.
    const ALLOWED: &[char] = &[
        '·', '—', '…', // punctuation, from Ubuntu-Light
        '▶', '⏹', '⟳', '⚠', // controls and warnings
        '📄', '🖵', '🗑', // buttons
    ];

    /// Every non-ASCII character in a string literal in the files that draw.
    ///
    /// Stops at each test module: the assertions below necessarily mention the
    /// characters they forbid, and scanning them would make the test fail on
    /// its own evidence.
    fn glyphs_in_source() -> Vec<char> {
        let mut found = Vec::new();
        for full in [include_str!("render.rs"), include_str!("wizard.rs")] {
            glyphs_in(full.split("#[cfg(test)]").next().unwrap_or(full), &mut found);
        }
        found
    }

    fn glyphs_in(source: &str, found: &mut Vec<char>) {
        let mut in_string = false;
        let mut escaped = false;

        for ch in source.chars() {
            match ch {
                _ if escaped => escaped = false,
                '\\' if in_string => escaped = true,
                '"' => in_string = !in_string,
                c if in_string && !c.is_ascii() && !found.contains(&c) => found.push(c),
                _ => {}
            }
        }
    }

    #[test]
    fn every_glyph_shown_is_one_egui_can_render() {
        let unknown: Vec<char> = glyphs_in_source()
            .into_iter()
            .filter(|c| !ALLOWED.contains(c))
            .collect();

        assert!(
            unknown.is_empty(),
            "these characters are not in egui's bundled fonts and will render as \
             boxes: {unknown:?}\nEither use an ASCII label or verify the glyph \
             against Ubuntu-Light / NotoEmoji-Regular / emoji-icon-font first."
        );
    }

    #[test]
    fn the_glyphs_that_were_tofu_stay_gone() {
        // U+2913 (⤓) and U+270E (✎) shipped as boxes on the Install and Edit
        // buttons; neither font has them.
        let source = include_str!("render.rs");
        for (name, ch) in [("U+2913", '\u{2913}'), ("U+270E", '\u{270E}')] {
            assert!(
                !ALLOWED.contains(&ch),
                "{name} is not renderable and must not be allow-listed"
            );
        }
        let ui_source = source.split("#[cfg(test)]").next().unwrap_or(source);
        // Written as escapes so this file never contains the glyphs literally.
        assert!(!ui_source.contains('\u{2913}'));
        assert!(!ui_source.contains('\u{270E}'));
    }
}
