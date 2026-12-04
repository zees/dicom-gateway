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
//! The New-instance dialog (plan 47).
//!
//! One page: a role, a name, the ports, the archive folder or the backend, an
//! optional web UI account. Everything is checked as it is typed, by
//! `config_edit::new_instance`, against the other configurations in the folder
//! and against this machine. The dialog only collects and checks; writing the
//! file and starting the service is the app's job, once the dialog hands it an
//! [`Outcome::Create`].

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{mpsc::Receiver, Arc},
    time::{Duration, Instant},
};

use dicom_gateway::{
    config_edit::new_instance::{
        self, Field, Findings, Neighbourhood, NewInstance, PacsForm, Role, ServiceCheck, Sibling,
    },
    instance::Scope,
};
use eframe::egui;

use super::{model::Instance, service};

/// How long the name has to stay unchanged before the service manager is
/// asked about it: each question is a process spawn.
const SERVICE_LOOKUP_DELAY: Duration = Duration::from_millis(400);

const ERROR: egui::Color32 = egui::Color32::from_rgb(200, 70, 70);
const WARNING: egui::Color32 = egui::Color32::from_rgb(200, 120, 60);

/// A service-manager answer, or why there is none.
type ServiceAnswer = Result<ServiceCheck, String>;
/// Name and scope a service-manager answer is for.
type ServiceKey = (String, Scope);

/// What the dialog asks the app to do after a frame.
pub enum Outcome {
    Close,
    Create {
        form: Box<NewInstance>,
        scope: Scope,
        /// Install and start it, then open the web UI. Otherwise only write it.
        then_start: bool,
    },
}

/// An open New-instance dialog.
pub struct WizardDialog {
    hood: Arc<Neighbourhood>,
    form: NewInstance,
    scope: Scope,

    /// The form `findings` was computed for; recomputed when it differs.
    checked: Option<(NewInstance, Scope, ServiceCheck)>,
    findings: Findings,

    /// Fields derived from the name follow it until edited by hand.
    edited_name: bool,
    edited_display: bool,
    edited_ae: bool,
    edited_archive: bool,

    /// Service-manager answers per (stem, scope).
    services: HashMap<ServiceKey, ServiceAnswer>,
    lookup: Option<(ServiceKey, Receiver<ServiceAnswer>)>,
    name_changed_at: Instant,

    picker: Option<Receiver<Option<PathBuf>>>,

    /// Set while the app writes the file; the buttons wait.
    busy: bool,
    /// Why the last Create failed.
    error: Option<String>,
    ctx: egui::Context,
}

/// Build what the new instance has to fit in with from the tray's own scan.
pub fn neighbourhood(folder: &Path, instances: &[Instance]) -> Neighbourhood {
    Neighbourhood {
        folder: folder.to_path_buf(),
        siblings: instances
            .iter()
            .filter_map(|i| i.loaded.as_ref().map(|cfg| Sibling { name: i.name.clone(), config: Arc::clone(cfg) }))
            .collect(),
        taken_stems: new_instance::stems_in(folder),
        port_in_use: Box::new(new_instance::port_in_use),
    }
}

pub fn open(hood: Neighbourhood, scope: Scope, ctx: egui::Context) -> WizardDialog {
    let form = new_instance::proposal(Role::Archive, &hood);
    WizardDialog {
        hood: Arc::new(hood),
        form,
        scope,
        checked: None,
        findings: Findings::default(),
        edited_name: false,
        edited_display: false,
        edited_ae: false,
        edited_archive: false,
        services: HashMap::new(),
        lookup: None,
        // Asked at once for the proposed name.
        name_changed_at: Instant::now() - SERVICE_LOOKUP_DELAY,
        picker: None,
        busy: false,
        error: None,
        ctx,
    }
}

impl WizardDialog {
    pub fn neighbourhood(&self) -> Arc<Neighbourhood> {
        Arc::clone(&self.hood)
    }

    /// The service-manager answer for the current name, as `check` wants it.
    pub fn service_check(&self) -> ServiceCheck {
        match self.services.get(&(self.form.stem.trim().to_string(), self.scope)) {
            Some(Ok(check)) => check.clone(),
            _ => ServiceCheck::Unknown,
        }
    }

    pub fn set_busy(&mut self, busy: bool) {
        self.busy = busy;
    }

    pub fn fail(&mut self, error: String) {
        self.busy = false;
        self.error = Some(error);
        // The folder changed or something else did: check again.
        self.checked = None;
    }

    fn lookup_state(&self) -> LookupState {
        let key = (self.form.stem.trim().to_string(), self.scope);
        match self.services.get(&key) {
            Some(Ok(_)) => LookupState::Known,
            Some(Err(e)) => LookupState::Failed(e.clone()),
            None => LookupState::Pending,
        }
    }

    /// Collect a finished lookup and start the next one when the name settled.
    fn poll_lookup(&mut self) {
        if let Some((key, rx)) = &self.lookup
            && let Ok(answer) = rx.try_recv()
        {
            self.services.insert(key.clone(), answer);
            self.lookup = None;
            self.checked = None;
        }

        let stem = self.form.stem.trim().to_string();
        let key = (stem.clone(), self.scope);
        if self.lookup.is_some() || self.services.contains_key(&key) || stem.is_empty() {
            return;
        }
        if self.name_changed_at.elapsed() < SERVICE_LOOKUP_DELAY {
            self.ctx.request_repaint_after(SERVICE_LOOKUP_DELAY);
            return;
        }

        let target = self.form.path(&self.hood.folder);
        let scope = self.scope;
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let answer = service::status(scope, &target).map(|status| {
                ServiceCheck::from_status(status.state.is_installed(), status.config.as_deref(), &target)
            });
            let _ = tx.send(answer);
            ctx.request_repaint();
        });
        self.lookup = Some((key, rx));
    }

    fn poll_picker(&mut self) {
        let Some(rx) = &self.picker else { return };
        match rx.try_recv() {
            Ok(Some(dir)) => {
                self.form.archive_dir = new_instance::display_archive_dir(&self.hood.folder, &dir);
                self.edited_archive = true;
                self.picker = None;
            }
            // Cancelled, or no picker on this desktop: the field stays as it was.
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picker = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    fn browse(&mut self) {
        let start = new_instance::resolve_archive_dir(&self.hood.folder, &self.form.archive_dir);
        let start = start
            .ancestors()
            .find(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.hood.folder.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        // The native dialog blocks until it is closed, which must not freeze
        // the window behind it.
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Archive folder")
                .set_directory(start)
                .pick_folder();
            let _ = tx.send(picked);
            ctx.request_repaint();
        });
        self.picker = Some(rx);
    }

    fn recheck(&mut self) {
        let service = self.service_check();
        let current = (self.form.clone(), self.scope, service.clone());
        if self.checked.as_ref() == Some(&current) {
            return;
        }
        self.findings = new_instance::check(&self.form, &self.hood, &service);
        self.checked = Some(current);
    }

    fn rename(&mut self, stem: String) {
        let derived = {
            let mut f = self.form.clone();
            new_instance::apply_name(&mut f, &stem);
            f
        };
        self.form.stem = stem;
        if !self.edited_display {
            self.form.display_name = derived.display_name;
        }
        if !self.edited_ae {
            self.form.ae_title = derived.ae_title;
        }
        if !self.edited_archive {
            self.form.archive_dir = derived.archive_dir;
        }
        self.name_changed_at = Instant::now();
    }

    fn set_role(&mut self, role: Role) {
        if role == self.form.role {
            return;
        }
        self.form.role = role;
        if !self.edited_name {
            let proposed = new_instance::proposal(role, &self.hood);
            self.rename(proposed.stem);
        }
        // Fields this role needs and the last one did not get a free value.
        new_instance::repropose_ports(&mut self.form, &self.hood);
    }
}

enum LookupState {
    Known,
    Pending,
    Failed(String),
}

/// Draw the dialog. Returns what the app should do once the frame is over.
pub fn show(ctx: &egui::Context, dialog: &mut WizardDialog) -> Option<Outcome> {
    dialog.poll_lookup();
    dialog.poll_picker();
    dialog.recheck();

    let mut open = true;
    let mut outcome = None;

    egui::Window::new("New instance")
        .collapsible(false)
        .resizable(false)
        .default_width(560.0)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.add_enabled_ui(!dialog.busy, |ui| body(ui, dialog));
            ui.add_space(8.0);
            outcome = buttons(ui, dialog);
        });

    if !open && !dialog.busy {
        outcome = Some(Outcome::Close);
    }
    outcome
}

fn body(ui: &mut egui::Ui, d: &mut WizardDialog) {
    ui.horizontal_wrapped(|ui| {
        for role in Role::ALL {
            if ui.radio(d.form.role == role, role.label()).clicked() {
                d.set_role(role);
            }
        }
    });
    ui.label(egui::RichText::new(d.form.role.description()).weak());
    ui.add_space(6.0);

    let folder = d.hood.folder.clone();
    let findings = d.findings.clone();

    egui::Grid::new("wizard_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        // Name
        ui.label("Name");
        let mut stem = d.form.stem.clone();
        ui.horizontal(|ui| {
            if ui.add(egui::TextEdit::singleline(&mut stem).desired_width(200.0)).changed() {
                d.edited_name = true;
            }
            ui.label(egui::RichText::new(format!("{}.toml", stem.trim())).weak());
        });
        ui.end_row();
        if stem != d.form.stem {
            d.rename(stem);
        }
        notes(ui, &findings, Field::Name);
        if let LookupState::Failed(e) = d.lookup_state() {
            ui.label("");
            ui.colored_label(WARNING, format!("Could not ask the service manager about this name: {e}"));
            ui.end_row();
        }

        ui.label("Display name");
        if ui.add(egui::TextEdit::singleline(&mut d.form.display_name).desired_width(200.0)).changed() {
            d.edited_display = true;
        }
        ui.end_row();

        ui.label(if d.form.role.has_scp() { "AE title" } else { "Calling AE title" });
        if ui.add(egui::TextEdit::singleline(&mut d.form.ae_title).desired_width(200.0)).changed() {
            d.edited_ae = true;
        }
        ui.end_row();
        notes(ui, &findings, Field::AeTitle);

        // Ports
        if d.form.role.has_scp() {
            port_row(ui, "DIMSE port", &mut d.form.dimse_port, &findings, Field::DimsePort);
        }
        if d.form.role.has_dicomweb() {
            port_row(ui, "DICOMweb port", &mut d.form.dicomweb_port, &findings, Field::DicomWebPort);
        }
        port_row(ui, "Web UI port", &mut d.form.admin_port, &findings, Field::AdminPort);

        // Role-specific
        match d.form.role {
            Role::Archive => {
                ui.label("Archive folder");
                ui.horizontal(|ui| {
                    if ui.add(egui::TextEdit::singleline(&mut d.form.archive_dir).desired_width(300.0)).changed() {
                        d.edited_archive = true;
                    }
                    if ui
                        .add_enabled(d.picker.is_none(), egui::Button::new("Browse…"))
                        .on_hover_text("Pick a folder. Typing or pasting a path works too.")
                        .clicked()
                    {
                        d.browse();
                    }
                });
                ui.end_row();
                ui.label("");
                let resolved = new_instance::resolve_archive_dir(&folder, d.form.archive_dir.trim());
                ui.label(egui::RichText::new(resolved.display().to_string()).monospace().weak());
                ui.end_row();
                notes(ui, &findings, Field::ArchiveDir);
            }
            Role::DimseToDicomWeb => {
                ui.label("DICOMweb server");
                ui.add(
                    egui::TextEdit::singleline(&mut d.form.backend_url)
                        .hint_text("http://pacs:8080/dicomweb")
                        .desired_width(300.0),
                );
                ui.end_row();
                notes(ui, &findings, Field::BackendUrl);
            }
            Role::DicomWebToDimse => {
                pacs_rows(ui, &mut d.form.pacs, &findings);
            }
        }

        if service::SCOPES.len() > 1 {
            ui.label("Service scope");
            egui::ComboBox::from_id_salt("wizard_scope")
                .selected_text(d.scope.as_str())
                .width(80.0)
                .show_ui(ui, |ui| {
                    for option in service::SCOPES {
                        ui.selectable_value(&mut d.scope, *option, option.as_str());
                    }
                });
            ui.end_row();
        }
    });

    ui.add_space(6.0);
    // Collapsed and empty by default (plan 47, decided 2026-11-12).
    egui::CollapsingHeader::new("Web UI account (optional)")
        .default_open(false)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(
                    "Without an account, anyone logged in to this machine can open the web UI \
                     and change this instance's configuration.",
                )
                .weak(),
            );
            egui::Grid::new("wizard_account").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                ui.label("User name");
                ui.add(egui::TextEdit::singleline(&mut d.form.admin_user).desired_width(200.0));
                ui.end_row();
                ui.label("Password");
                ui.add(egui::TextEdit::singleline(&mut d.form.admin_password).password(true).desired_width(200.0));
                ui.end_row();
                notes(ui, &findings, Field::Account);
            });
        });
    // A refused account must not hide inside a collapsed section.
    if let Some(e) = findings.error(Field::Account) {
        ui.colored_label(ERROR, format!("Web UI account: {e}"));
    }

    if let Some(e) = findings.error(Field::Form) {
        ui.colored_label(ERROR, e);
    }
    for w in findings.warnings_for(Field::Form) {
        ui.colored_label(WARNING, w);
    }
}

fn port_row(ui: &mut egui::Ui, label: &str, value: &mut String, findings: &Findings, field: Field) {
    ui.label(label);
    ui.add(egui::TextEdit::singleline(value).desired_width(80.0));
    ui.end_row();
    notes(ui, findings, field);
}

fn pacs_rows(ui: &mut egui::Ui, pacs: &mut PacsForm, findings: &Findings) {
    ui.label("PACS AE title");
    ui.add(egui::TextEdit::singleline(&mut pacs.ae_title).desired_width(200.0));
    ui.end_row();
    notes(ui, findings, Field::PacsAeTitle);

    ui.label("PACS host");
    ui.add(egui::TextEdit::singleline(&mut pacs.host).hint_text("pacs.example.org").desired_width(200.0));
    ui.end_row();
    notes(ui, findings, Field::PacsHost);

    ui.label("PACS port");
    ui.add(egui::TextEdit::singleline(&mut pacs.port).hint_text("104").desired_width(80.0));
    ui.end_row();
    notes(ui, findings, Field::PacsPort);
}

/// The error and warnings for a field, each on a grid row of its own.
fn notes(ui: &mut egui::Ui, findings: &Findings, field: Field) {
    if let Some(e) = findings.error(field) {
        ui.label("");
        ui.colored_label(ERROR, e);
        ui.end_row();
    }
    for w in findings.warnings_for(field) {
        ui.label("");
        ui.colored_label(WARNING, format!("⚠ {w}"));
        ui.end_row();
    }
}

fn buttons(ui: &mut egui::Ui, d: &mut WizardDialog) -> Option<Outcome> {
    if let Some(e) = &d.error {
        ui.colored_label(ERROR, e);
    }

    let pending = matches!(d.lookup_state(), LookupState::Pending);
    let ready = d.findings.is_ok() && !pending && !d.busy;

    let mut outcome = None;
    ui.horizontal(|ui| {
        let hover = if d.busy {
            "Writing the configuration…"
        } else if pending {
            "Checking whether a service with this name exists…"
        } else if !d.findings.is_ok() {
            "Fix the fields marked in red first."
        } else {
            ""
        };

        let start = ui.add_enabled(ready, egui::Button::new("Create & start"));
        let start = if ready {
            start.on_hover_text("Write the configuration, install and start the service, then open its web UI")
        } else {
            start.on_disabled_hover_text(hover)
        };
        if start.clicked() {
            outcome = Some(create(d, true));
        }

        let only = ui.add_enabled(ready, egui::Button::new("Create only"));
        let only = if ready {
            only.on_hover_text("Only write the configuration; install it later from its row")
        } else {
            only.on_disabled_hover_text(hover)
        };
        if only.clicked() {
            outcome = Some(create(d, false));
        }

        if ui.add_enabled(!d.busy, egui::Button::new("Cancel")).clicked() {
            outcome = Some(Outcome::Close);
        }
        if d.busy {
            ui.spinner();
        }
    });
    outcome
}

/// Whether the web UI at `url` answers its unauthenticated `/health`.
///
/// "Running" from the service manager is not enough: an admin listener the
/// configuration refuses is only logged, and the gateway carries on serving
/// DICOM without it. One request line over a plain socket is all this needs,
/// so the tray takes no HTTP client for it. An HTTPS UI cannot be asked that
/// way; there, accepting the connection has to do.
pub fn web_ui_answers(url: &str) -> bool {
    use std::io::{Read as _, Write as _};
    use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};

    let (tls, rest) = match url.split_once("://") {
        Some(("https", rest)) => (true, rest),
        Some((_, rest)) => (false, rest),
        None => (false, url),
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let Some(addr): Option<SocketAddr> = authority.to_socket_addrs().ok().and_then(|mut a| a.next()) else {
        return false;
    };

    let timeout = Duration::from_secs(1);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, timeout) else { return false };
    if tls {
        return true;
    }
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let request = format!("GET /health HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 16];
    let mut read = 0;
    while read < head.len() {
        match stream.read(&mut head[read..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => read += n,
        }
    }
    let head = String::from_utf8_lossy(&head[..read]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

fn create(d: &mut WizardDialog, then_start: bool) -> Outcome {
    d.error = None;
    Outcome::Create { form: Box::new(d.form.clone()), scope: d.scope, then_start }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One canned HTTP reply on a loopback port.
    fn serve_once(reply: &'static str) -> String {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(reply.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}/")
    }

    #[test]
    fn a_healthy_ui_answers() {
        assert!(web_ui_answers(&serve_once("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")));
    }

    #[test]
    fn an_error_is_not_health() {
        assert!(!web_ui_answers(&serve_once("HTTP/1.1 503 Service Unavailable\r\n\r\n")));
    }

    #[test]
    fn nothing_listening_is_not_health() {
        // Bind and drop: the port is free again, and nothing answers on it.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!web_ui_answers(&format!("http://127.0.0.1:{port}/")));
    }
}
