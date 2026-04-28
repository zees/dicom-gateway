#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use dicom_broker::config::{
    self, BackendMode, FrontendMode, FrontendTlsVersionMode, RetrieveMethod,
};
use eframe::egui;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use toml_edit::{value, Array, DocumentMut, Item, Table};

// ── Editable mirror structs (all Strings for text inputs) ─────────────────────

#[derive(Default)]
struct ScpEdit {
    ae_title: String,
    host: String,
    port: String,
    max_pdu: String,
    max_assoc: String,
}

#[derive(Default)]
struct FrontendEdit {
    mode: usize, // 0=dimse 1=dicomweb 2=both
    bind_addr: String,
    tls_version_mode: usize, // 0=tls13 1=tls13_fallback_tls12 2=tls12
    tls_dimse_enabled: bool,
    tls_dicomweb_enabled: bool,
    tls_cert: String,
    tls_key: String,
}

#[derive(Default)]
struct BackendEdit {
    mode: usize, // 0=archive 1=dicomweb 2=dimse
}

#[derive(Default)]
struct DicomWebBackendEdit {
    base_url: String,
}

#[derive(Default)]
struct ArchiveEdit {
    dir: String,
    accept_any_aet: bool,
    allowed_callers: Vec<AllowedCallerEdit>,
}

#[derive(Default, Clone)]
struct AllowedCallerEdit {
    ip: String,
    aet: String,
}

#[derive(Default)]
struct DimseClientEdit {
    host: String,
    port: String,
    calling_aet: String,
    called_aet: String,
    max_connections: String,
    retrieve_method: usize, // 0=c_get 1=c_move
    move_aet: String,
    move_port: String,
    tls_server_name: String,
    tls_ca_cert: String,
    tls_client_cert: String,
    tls_client_key: String,
}

#[derive(Default, Clone)]
struct MoveDestEdit {
    ae_title: String,
    host: String,
    port: String,
    tls_server_name: String,
    tls_ca_cert: String,
    tls_client_cert: String,
    tls_client_key: String,
}

#[derive(Default)]
struct LogEdit {
    level: usize, // 0=trace 1=debug 2=info 3=warn 4=error
    file: String,
}

// ── Main app ──────────────────────────────────────────────────────────────────

struct ConfigApp {
    config_path: PathBuf,
    scp: ScpEdit,
    frontend: FrontendEdit,
    backend: BackendEdit,
    dw_backend: DicomWebBackendEdit,
    archive: ArchiveEdit,
    dimse_client: DimseClientEdit,
    move_destinations: Vec<MoveDestEdit>,
    log: LogEdit,
    cert_dialog: Option<CertDialogState>,
    status: String,
    status_error: bool,
}

const FRONTEND_MODES: &[&str] = &["dimse", "dicomweb", "both"];
const FRONTEND_TLS_VERSION_MODE_LABELS: &[&str] = &[
    "TLS 1.3",
    "TLS 1.3 with fallback 1.2",
    "TLS 1.2",
];
const BACKEND_MODES: &[&str] = &["archive", "dicomweb", "dimse"];
const RETRIEVE_METHODS: &[&str] = &["c_get", "c_move"];
const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

#[derive(Clone, Copy)]
enum FrontendTlsTarget {
    Dimse,
    DicomWeb,
}

#[derive(Default, Clone)]
struct CertDetailsEdit {
    common_name: String,
    organization: String,
    organizational_unit: String,
    country: String,
    state_or_province: String,
    locality: String,
    san_dns_csv: String,
    san_ip_csv: String,
    valid_from_ymd: String,
    valid_to_ymd: String,
}

struct CertDialogState {
    target: FrontendTlsTarget,
    details: CertDetailsEdit,
}

impl ConfigApp {
    fn load(path: PathBuf) -> Self {
        let mut app = Self {
            config_path: path.clone(),
            scp: ScpEdit::default(),
            frontend: FrontendEdit::default(),
            backend: BackendEdit::default(),
            dw_backend: DicomWebBackendEdit::default(),
            archive: ArchiveEdit { accept_any_aet: true, ..Default::default() },
            dimse_client: DimseClientEdit { max_connections: "10".into(), ..Default::default() },
            move_destinations: vec![],
            log: LogEdit { level: 2, ..Default::default() },
            cert_dialog: None,
            status: String::new(),
            status_error: false,
        };
        app.reload();
        app
    }

    fn reload(&mut self) {
        match config::load(&self.config_path) {
            Ok(cfg) => {
                // SCP (nested under frontend)
                self.scp.ae_title = cfg.frontend.scp.ae_title.clone();
                self.scp.host = cfg.frontend.scp.host.clone();
                self.scp.port = cfg.frontend.scp.port.to_string();
                self.scp.max_pdu = cfg.frontend.scp.max_pdu_length.to_string();
                self.scp.max_assoc = cfg.frontend.scp.max_associations.to_string();

                // Frontend
                self.frontend.mode = match cfg.frontend.mode {
                    FrontendMode::Dimse => 0,
                    FrontendMode::DicomWeb => 1,
                    FrontendMode::Both => 2,
                };
                self.frontend.bind_addr = cfg.frontend.dicomweb
                    .as_ref().map(|c| c.bind_addr.clone()).unwrap_or_default();
                self.frontend.tls_version_mode = match cfg.frontend.tls_version_mode {
                    FrontendTlsVersionMode::Tls13 => 0,
                    FrontendTlsVersionMode::Tls13WithFallback12 => 1,
                    FrontendTlsVersionMode::Tls12 => 2,
                };
                self.frontend.tls_dimse_enabled = cfg.frontend.dimse_tls_enabled();
                self.frontend.tls_dicomweb_enabled = cfg.frontend.dicomweb_tls_enabled();
                self.frontend.tls_cert = cfg.frontend.tls_cert
                    .as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                self.frontend.tls_key = cfg.frontend.tls_key
                    .as_ref().map(|p| p.display().to_string()).unwrap_or_default();

                // Backend
                self.backend.mode = match cfg.backend.mode {
                    BackendMode::Archive => 0,
                    BackendMode::DicomWeb => 1,
                    BackendMode::Dimse => 2,
                };

                // DICOMWeb backend
                self.dw_backend.base_url = cfg.dicomweb
                    .as_ref().map(|c| c.base_url.clone()).unwrap_or_default();

                // Archive backend
                if let Some(arc) = &cfg.archive {
                    self.archive.dir = arc.dir.display().to_string();
                    self.archive.accept_any_aet = arc.accept_any_aet;
                    self.archive.allowed_callers = arc.allowed_callers.iter().map(|c| AllowedCallerEdit {
                        ip: c.ip.clone().unwrap_or_default(),
                        aet: c.aet.clone().unwrap_or_default(),
                    }).collect();
                }

                // DIMSE client backend
                if let Some(dc) = &cfg.dimse_client {
                    self.dimse_client.host = dc.host.clone();
                    self.dimse_client.port = dc.port.to_string();
                    self.dimse_client.calling_aet = dc.calling_ae_title.clone();
                    self.dimse_client.called_aet = dc.called_ae_title.clone();
                    self.dimse_client.max_connections = dc.max_connections.to_string();
                    self.dimse_client.retrieve_method = match dc.retrieve_method {
                        RetrieveMethod::CGet => 0,
                        RetrieveMethod::CMove => 1,
                    };
                    self.dimse_client.move_aet = dc.move_aet.clone().unwrap_or_default();
                    self.dimse_client.move_port = dc.move_port.map(|p| p.to_string()).unwrap_or_default();
                    self.dimse_client.tls_server_name = dc.tls_server_name.clone().unwrap_or_default();
                    self.dimse_client.tls_ca_cert = dc.tls_ca_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                    self.dimse_client.tls_client_cert = dc.tls_client_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                    self.dimse_client.tls_client_key = dc.tls_client_key.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                }

                // Move destinations
                self.move_destinations = cfg.move_destinations.iter().map(|m| MoveDestEdit {
                    ae_title: m.ae_title.clone(),
                    host: m.host.clone(),
                    port: m.port.to_string(),
                    tls_server_name: m.tls_server_name.clone().unwrap_or_default(),
                    tls_ca_cert: m.tls_ca_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    tls_client_cert: m.tls_client_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    tls_client_key: m.tls_client_key.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                }).collect();

                // Log
                self.log.level = LOG_LEVELS.iter().position(|&l| l == cfg.log.level.as_str()).unwrap_or(2);
                self.log.file = cfg.log.file.clone().unwrap_or_default();

                self.status = format!("Loaded {}", self.config_path.display());
                self.status_error = false;
            }
            Err(e) => {
                self.status = format!("Load error: {e}");
                self.status_error = true;
            }
        }
    }

    fn save(&mut self) {
        // Read original document for round-trip preservation
        let original_text = match std::fs::read_to_string(&self.config_path) {
            Ok(t) => t,
            Err(e) => {
                self.status = format!("Cannot read file: {e}");
                self.status_error = true;
                return;
            }
        };

        let mut doc: DocumentMut = match original_text.parse() {
            Ok(d) => d,
            Err(e) => {
                self.status = format!("Cannot parse TOML: {e}");
                self.status_error = true;
                return;
            }
        };

        // Remove legacy top-level [scp] if present
        doc.remove("scp");

        // [frontend]
        {
            let fe = doc["frontend"].or_insert(Item::Table(Table::new()));
            let t = fe.as_table_mut().unwrap();
            t["mode"] = value(FRONTEND_MODES[self.frontend.mode]);

            // [frontend.scp]
            {
                let scp = t["scp"].or_insert(Item::Table(Table::new()));
                let st = scp.as_table_mut().unwrap();
                st["ae_title"] = value(self.scp.ae_title.trim());
                st["host"] = value(self.scp.host.trim());
                if let Ok(p) = self.scp.port.trim().parse::<i64>() { st["port"] = value(p); }
                if let Ok(p) = self.scp.max_pdu.trim().parse::<i64>() { st["max_pdu_length"] = value(p); }
                if let Ok(p) = self.scp.max_assoc.trim().parse::<i64>() { st["max_associations"] = value(p); }
            }

            let has_dw = self.frontend.mode == 1 || self.frontend.mode == 2;
            if has_dw {
                let dw = t["dicomweb"].or_insert(Item::Table(Table::new()));
                let dt = dw.as_table_mut().unwrap();
                dt["bind_addr"] = value(self.frontend.bind_addr.trim());
            } else {
                t.remove("dicomweb");
            }
            set_optional_str(t, "tls_cert", &self.frontend.tls_cert);
            set_optional_str(t, "tls_key", &self.frontend.tls_key);
            t["tls_version_mode"] = value(match self.frontend.tls_version_mode {
                0 => FrontendTlsVersionMode::Tls13.as_str(),
                1 => FrontendTlsVersionMode::Tls13WithFallback12.as_str(),
                2 => FrontendTlsVersionMode::Tls12.as_str(),
                _ => FrontendTlsVersionMode::Tls13.as_str(),
            });
            t["tls_dimse_enabled"] = value(self.frontend.tls_dimse_enabled);
            t["tls_dicomweb_enabled"] = value(self.frontend.tls_dicomweb_enabled);
        }

        // [backend]
        {
            let be = doc["backend"].or_insert(Item::Table(Table::new()));
            let t = be.as_table_mut().unwrap();
            t["mode"] = value(BACKEND_MODES[self.backend.mode]);
        }

        // [dicomweb] (backend)
        match self.backend.mode {
            1 => {
                let dw = doc["dicomweb"].or_insert(Item::Table(Table::new()));
                let t = dw.as_table_mut().unwrap();
                t["base_url"] = value(self.dw_backend.base_url.trim());
            }
            _ => { doc.remove("dicomweb"); }
        }

        // [archive]
        match self.backend.mode {
            0 => {
                let arc = doc["archive"].or_insert(Item::Table(Table::new()));
                let t = arc.as_table_mut().unwrap();
                t["dir"] = value(self.archive.dir.trim());
                t["accept_any_aet"] = value(self.archive.accept_any_aet);
                // allowed_callers
                if self.archive.allowed_callers.is_empty() {
                    t.remove("allowed_callers");
                } else {
                    let mut arr = Array::new();
                    for c in &self.archive.allowed_callers {
                        let mut inner = toml_edit::InlineTable::new();
                        if !c.ip.trim().is_empty() {
                            inner.insert("ip", c.ip.trim().into());
                        }
                        if !c.aet.trim().is_empty() {
                            inner.insert("aet", c.aet.trim().into());
                        }
                        arr.push(toml_edit::Value::InlineTable(inner));
                    }
                    t["allowed_callers"] = Item::Value(toml_edit::Value::Array(arr));
                }
            }
            _ => {
                // Only remove if backend is NOT archive AND not "both" frontend (which always needs archive)
                if self.frontend.mode != 2 {
                    doc.remove("archive");
                }
            }
        }

        // [dimse_client]
        match self.backend.mode {
            2 => {
                let dc = doc["dimse_client"].or_insert(Item::Table(Table::new()));
                let t = dc.as_table_mut().unwrap();
                t["host"] = value(self.dimse_client.host.trim());
                if let Ok(p) = self.dimse_client.port.trim().parse::<i64>() { t["port"] = value(p); }
                t["calling_ae_title"] = value(self.dimse_client.calling_aet.trim());
                t["called_ae_title"] = value(self.dimse_client.called_aet.trim());
                if let Ok(p) = self.dimse_client.max_connections.trim().parse::<i64>() { t["max_connections"] = value(p); }
                t["retrieve_method"] = value(RETRIEVE_METHODS[self.dimse_client.retrieve_method]);
                set_optional_str(t, "move_aet", &self.dimse_client.move_aet);
                if let Ok(p) = self.dimse_client.move_port.trim().parse::<i64>() {
                    t["move_port"] = value(p);
                } else {
                    t.remove("move_port");
                }
                set_optional_str(t, "tls_server_name", &self.dimse_client.tls_server_name);
                set_optional_str(t, "tls_ca_cert", &self.dimse_client.tls_ca_cert);
                set_optional_str(t, "tls_client_cert", &self.dimse_client.tls_client_cert);
                set_optional_str(t, "tls_client_key", &self.dimse_client.tls_client_key);
            }
            _ => { doc.remove("dimse_client"); }
        }

        // [[move_destinations]]
        if self.move_destinations.is_empty() {
            doc.remove("move_destinations");
        } else {
            let mut arr = toml_edit::ArrayOfTables::new();
            for dest in &self.move_destinations {
                let mut t = Table::new();
                t["ae_title"] = value(dest.ae_title.trim());
                t["host"] = value(dest.host.trim());
                if let Ok(p) = dest.port.trim().parse::<i64>() { t["port"] = value(p); }
                set_optional_str(&mut t, "tls_server_name", &dest.tls_server_name);
                set_optional_str(&mut t, "tls_ca_cert", &dest.tls_ca_cert);
                set_optional_str(&mut t, "tls_client_cert", &dest.tls_client_cert);
                set_optional_str(&mut t, "tls_client_key", &dest.tls_client_key);
                arr.push(t);
            }
            doc["move_destinations"] = Item::ArrayOfTables(arr);
        }

        // [log]
        {
            let log = doc["log"].or_insert(Item::Table(Table::new()));
            let t = log.as_table_mut().unwrap();
            t["level"] = value(LOG_LEVELS[self.log.level]);
            set_optional_str(t, "file", &self.log.file);
        }

        let warnings = self.frontend_tls_config_warnings();

        match std::fs::write(&self.config_path, doc.to_string()) {
            Ok(_) => {
                if warnings.is_empty() {
                    self.status = format!("Saved {}", self.config_path.display());
                    self.status_error = false;
                } else {
                    self.status = format!(
                        "Saved {} (Warning: {})",
                        self.config_path.display(),
                        warnings.join("; ")
                    );
                    self.status_error = true;
                }
            }
            Err(e) => {
                self.status = format!("Save error: {e}");
                self.status_error = true;
            }
        }
    }

    fn frontend_tls_prefix_and_host_hint(
        &self,
        target: FrontendTlsTarget,
    ) -> (&'static str, Option<String>) {
        match target {
            FrontendTlsTarget::Dimse => ("dimse-frontend", Some(self.scp.host.trim().to_string())),
            FrontendTlsTarget::DicomWeb => (
                "dicomweb-frontend",
                extract_host_from_bind_addr(self.frontend.bind_addr.trim()),
            ),
        }
    }

    fn open_cert_dialog(&mut self, target: FrontendTlsTarget) {
        let (prefix, host_hint) = self.frontend_tls_prefix_and_host_hint(target);
        let mut details = CertDetailsEdit {
            common_name: prefix.to_string(),
            organization: "dicom-broker".to_string(),
            san_dns_csv: "localhost".to_string(),
            san_ip_csv: "127.0.0.1,::1".to_string(),
            valid_from_ymd: "2026-01-01".to_string(),
            valid_to_ymd: "2036-01-01".to_string(),
            ..Default::default()
        };

        if let Some(host) = host_hint.map(|h| h.trim().to_string()) {
            if !host.is_empty() && host != "0.0.0.0" && host != "::" {
                if host.parse::<IpAddr>().is_ok() {
                    details.san_ip_csv = merge_csv_values(&details.san_ip_csv, &host);
                } else {
                    details.san_dns_csv = merge_csv_values(&details.san_dns_csv, &host);
                }
            }
        }

        self.cert_dialog = Some(CertDialogState { target, details });
    }

    fn generate_self_signed_frontend_tls(
        &mut self,
        target: FrontendTlsTarget,
        details: &CertDetailsEdit,
    ) {
        let (prefix, _) = self.frontend_tls_prefix_and_host_hint(target);

        let base_dir = self
            .config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let cert_path = base_dir.join(format!("{prefix}-selfsigned-cert.pem"));
        let key_path = base_dir.join(format!("{prefix}-selfsigned-key.pem"));

        match create_self_signed_cert_and_key(details) {
            Ok((cert_pem, key_pem)) => {
                if let Err(e) = std::fs::write(&cert_path, cert_pem) {
                    self.status = format!("Failed to write cert: {e}");
                    self.status_error = true;
                    return;
                }
                if let Err(e) = std::fs::write(&key_path, key_pem) {
                    self.status = format!("Failed to write key: {e}");
                    self.status_error = true;
                    return;
                }

                // Frontend TLS paths are shared by DIMSE and DICOMWeb listeners.
                self.frontend.tls_cert = cert_path.display().to_string();
                self.frontend.tls_key = key_path.display().to_string();
                match target {
                    FrontendTlsTarget::Dimse => self.frontend.tls_dimse_enabled = true,
                    FrontendTlsTarget::DicomWeb => self.frontend.tls_dicomweb_enabled = true,
                }
                self.status = format!(
                    "Created self-signed cert and key: {}, {}",
                    cert_path.display(),
                    key_path.display()
                );
                self.status_error = false;
            }
            Err(e) => {
                self.status = format!("Certificate generation failed: {e}");
                self.status_error = true;
            }
        }
    }

    fn show_cert_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.cert_dialog.is_some();
        let mut action: Option<(FrontendTlsTarget, CertDetailsEdit)> = None;

        if let Some(dialog) = self.cert_dialog.as_mut() {
            let mut clicked_generate = false;
            let mut clicked_cancel = false;
            egui::Window::new("Create self-signed certificate")
                .collapsible(false)
                .resizable(true)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Certificate subject fields");
                    ui.separator();
                    egui::Grid::new("cert_subject_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Common Name (CN)");
                            ui.text_edit_singleline(&mut dialog.details.common_name);
                            ui.end_row();
                            ui.label("Organization (O)");
                            ui.text_edit_singleline(&mut dialog.details.organization);
                            ui.end_row();
                            ui.label("Org Unit (OU)");
                            ui.text_edit_singleline(&mut dialog.details.organizational_unit);
                            ui.end_row();
                            ui.label("Country (C)");
                            ui.text_edit_singleline(&mut dialog.details.country);
                            ui.end_row();
                            ui.label("State/Province (ST)");
                            ui.text_edit_singleline(&mut dialog.details.state_or_province);
                            ui.end_row();
                            ui.label("Locality (L)");
                            ui.text_edit_singleline(&mut dialog.details.locality);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.label("Subject Alternative Names (comma-separated)");
                    egui::Grid::new("cert_san_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("DNS SANs");
                            ui.text_edit_singleline(&mut dialog.details.san_dns_csv);
                            ui.end_row();
                            ui.label("IP SANs");
                            ui.text_edit_singleline(&mut dialog.details.san_ip_csv);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.label("Validity (YYYY-MM-DD)");
                    egui::Grid::new("cert_validity_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Valid from");
                            ui.text_edit_singleline(&mut dialog.details.valid_from_ymd);
                            ui.end_row();
                            ui.label("Valid to");
                            ui.text_edit_singleline(&mut dialog.details.valid_to_ymd);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Generate").clicked() {
                            clicked_generate = true;
                        }
                        if ui.button("Cancel").clicked() {
                            clicked_cancel = true;
                        }
                    });
                });

            if clicked_generate {
                action = Some((dialog.target, dialog.details.clone()));
                open = false;
            }
            if clicked_cancel {
                open = false;
            }
        }

        if !open {
            self.cert_dialog = None;
        }
        if let Some((target, details)) = action {
            self.generate_self_signed_frontend_tls(target, &details);
        }
    }

    fn frontend_tls_config_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let cert_missing = self.frontend.tls_cert.trim().is_empty();
        let key_missing = self.frontend.tls_key.trim().is_empty();
        let missing_material = cert_missing || key_missing;

        let dimse_active = self.frontend.mode == 0 || self.frontend.mode == 2;
        if dimse_active && self.frontend.tls_dimse_enabled && missing_material {
            warnings.push("DIMSE frontend TLS is enabled but cert/key files are missing".to_string());
        }

        let dicomweb_active = self.frontend.mode == 1 || self.frontend.mode == 2;
        if dicomweb_active && self.frontend.tls_dicomweb_enabled && missing_material {
            warnings.push("DICOMWeb frontend TLS is enabled but cert/key files are missing".to_string());
        }

        warnings
    }
}

fn set_optional_str(table: &mut Table, key: &str, val: &str) {
    let v = val.trim();
    if v.is_empty() {
        table.remove(key);
    } else {
        table[key] = value(v);
    }
}

fn extract_host_from_bind_addr(bind_addr: &str) -> Option<String> {
    let trimmed = bind_addr.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(stripped) = trimmed.strip_prefix('[') {
        if let Some(end) = stripped.find(']') {
            return Some(stripped[..end].to_string());
        }
    }

    if let Some((host, _)) = trimmed.rsplit_once(':') {
        if !host.is_empty() {
            return Some(host.to_string());
        }
    }

    Some(trimmed.to_string())
}

fn parse_csv_items(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn merge_csv_values(base: &str, extra: &str) -> String {
    let mut merged = parse_csv_items(base);
    for item in parse_csv_items(extra) {
        if !merged.iter().any(|existing| existing == &item) {
            merged.push(item);
        }
    }
    merged.join(",")
}

fn parse_ymd_date(input: &str, field_name: &str) -> Result<Option<time::OffsetDateTime>, String> {
    let text = input.trim();
    if text.is_empty() {
        return Ok(None);
    }

    let mut parts = text.split('-');
    let year = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<i32>()
        .map_err(|_| format!("{field_name} has invalid year"))?;
    let month = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<u8>()
        .map_err(|_| format!("{field_name} has invalid month"))?;
    let day = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<u8>()
        .map_err(|_| format!("{field_name} has invalid day"))?;
    if parts.next().is_some() {
        return Err(format!("{field_name} must be YYYY-MM-DD"));
    }

    let month = time::Month::try_from(month)
        .map_err(|_| format!("{field_name} has invalid month"))?;
    let date = time::Date::from_calendar_date(year, month, day)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    let datetime = date
        .with_hms(0, 0, 0)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    Ok(Some(datetime.assume_utc()))
}

fn create_self_signed_cert_and_key(details: &CertDetailsEdit) -> Result<(String, String), String> {
    let mut subject_alt_names = parse_csv_items(&details.san_dns_csv);
    let mut san_ips = parse_csv_items(&details.san_ip_csv);
    if subject_alt_names.is_empty() && san_ips.is_empty() {
        subject_alt_names.push("localhost".to_string());
        san_ips.push("127.0.0.1".to_string());
        san_ips.push("::1".to_string());
    }

    let mut params = rcgen::CertificateParams::new(subject_alt_names)
        .map_err(|e| format!("could not build certificate parameters: {e}"))?;
    let mut dn = rcgen::DistinguishedName::new();
    let common_name = details.common_name.trim();
    dn.push(
        rcgen::DnType::CommonName,
        if common_name.is_empty() {
            "dicom-broker-selfsigned"
        } else {
            common_name
        },
    );
    let organization = details.organization.trim();
    if !organization.is_empty() {
        dn.push(rcgen::DnType::OrganizationName, organization);
    }
    let organizational_unit = details.organizational_unit.trim();
    if !organizational_unit.is_empty() {
        dn.push(rcgen::DnType::OrganizationalUnitName, organizational_unit);
    }
    let country = details.country.trim();
    if !country.is_empty() {
        dn.push(rcgen::DnType::CountryName, country);
    }
    let state_or_province = details.state_or_province.trim();
    if !state_or_province.is_empty() {
        dn.push(rcgen::DnType::StateOrProvinceName, state_or_province);
    }
    let locality = details.locality.trim();
    if !locality.is_empty() {
        dn.push(rcgen::DnType::LocalityName, locality);
    }
    params.distinguished_name = dn;

    for ip_text in san_ips {
        let ip = ip_text
            .parse::<IpAddr>()
            .map_err(|_| format!("Invalid SAN IP: {ip_text}"))?;
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(ip));
    }

    let not_before = parse_ymd_date(&details.valid_from_ymd, "Valid from")?;
    let not_after = parse_ymd_date(&details.valid_to_ymd, "Valid to")?;
    if let Some(v) = not_before {
        params.not_before = v;
    }
    if let Some(v) = not_after {
        params.not_after = v;
    }
    if params.not_after <= params.not_before {
        return Err("Valid to must be after valid from".to_string());
    }

    let signing_key = rcgen::KeyPair::generate()
        .map_err(|e| format!("could not generate private key: {e}"))?;
    let cert = params
        .self_signed(&signing_key)
        .map_err(|e| format!("could not build certificate: {e}"))?;
    let cert_pem = cert.pem();
    let key_pem = signing_key.serialize_pem();
    Ok((cert_pem, key_pem))
}

// ── egui rendering ────────────────────────────────────────────────────────────

impl eframe::App for ConfigApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // ── Top bar: file path ────────────────────────────────────────────────
        egui::Panel::top("top_bar").show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Config file:");
                ui.monospace(self.config_path.display().to_string());
                if ui.button("Open…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("TOML", &["toml"])
                        .pick_file()
                    {
                        self.config_path = path;
                        self.reload();
                    }
                }
            });
        });

        // ── Bottom bar: save / reload / status ────────────────────────────────
        egui::Panel::bottom("bottom_bar").show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("💾  Save").clicked() { self.save(); }
                ui.separator();
                if ui.button("↺  Reload").clicked() { self.reload(); }
                ui.separator();
                if !self.status.is_empty() {
                    let color = if self.status_error { egui::Color32::RED } else { egui::Color32::GREEN };
                    ui.colored_label(color, &self.status);
                }
            });
        });

        // ── Log panel: full-width strip above the save bar ────────────────────
        egui::Panel::bottom("log_panel").show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Logging");
                ui.separator();
                ui.label("Level");
                egui::ComboBox::from_id_salt("log_level")
                    .selected_text(LOG_LEVELS[self.log.level])
                    .show_ui(ui, |ui| {
                        for (i, &l) in LOG_LEVELS.iter().enumerate() {
                            ui.selectable_value(&mut self.log.level, i, l);
                        }
                    });
                ui.separator();
                ui.label("Log file");
                ui.text_edit_singleline(&mut self.log.file);
                if ui.small_button("…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().save_file() {
                        self.log.file = p.display().to_string();
                    }
                }
            });
        });

        // ── Left panel: Frontend ──────────────────────────────────────────────
        egui::Panel::left("frontend_panel")
            .resizable(true)
            .default_size(ctx.content_rect().width() / 2.0)
            .show_inside(ui, |ui| {
                ui.heading("Frontend");
                ui.separator();
                egui::ScrollArea::vertical().id_salt("fe_scroll").show(ui, |ui| {
                    egui::Grid::new("fe_mode_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                        ui.label("Mode");
                        egui::ComboBox::from_id_salt("fe_mode")
                            .selected_text(FRONTEND_MODES[self.frontend.mode])
                            .show_ui(ui, |ui| {
                                for (i, &m) in FRONTEND_MODES.iter().enumerate() {
                                    ui.selectable_value(&mut self.frontend.mode, i, m);
                                }
                            });
                        ui.end_row();
                    });

                    // DIMSE SCP — shown when mode is dimse or both
                    if self.frontend.mode == 0 || self.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("DIMSE SCP listener").strong());
                        ui.separator();
                        ui.checkbox(&mut self.frontend.tls_dimse_enabled, "Enable TLS for DIMSE frontend");
                        egui::Grid::new("scp_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                            ui.label("AE Title");
                            ui.text_edit_singleline(&mut self.scp.ae_title);
                            ui.end_row();
                            ui.label("Host");
                            ui.text_edit_singleline(&mut self.scp.host);
                            ui.end_row();
                            ui.label("Port");
                            ui.text_edit_singleline(&mut self.scp.port);
                            ui.end_row();
                            ui.label("Max PDU length");
                            ui.text_edit_singleline(&mut self.scp.max_pdu);
                            ui.end_row();
                            ui.label("Max associations");
                            ui.text_edit_singleline(&mut self.scp.max_assoc);
                            ui.end_row();
                        });
                        // Allowed callers live in [archive] in the TOML but are an SCP access-control concern
                        if self.backend.mode == 0 {
                            ui.add_space(4.0);
                            show_allowed_callers(ui, &mut self.archive);
                        }
                    }

                    // DICOMWeb HTTP — shown when mode is dicomweb or both
                    if self.frontend.mode == 1 || self.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("DICOMWeb HTTP listener").strong());
                        ui.separator();
                        ui.checkbox(&mut self.frontend.tls_dicomweb_enabled, "Enable TLS for DICOMWeb frontend");
                        egui::Grid::new("fe_dw_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                            ui.label("Bind address");
                            ui.text_edit_singleline(&mut self.frontend.bind_addr);
                            ui.end_row();
                        });
                    }

                    // TLS — always shown (shared between SCP and HTTP)
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("TLS settings (shared)").strong());
                    ui.separator();
                    egui::Grid::new("fe_tls_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                        ui.label("Protocol versions");
                        egui::ComboBox::from_id_salt("fe_tls_version_mode")
                            .selected_text(
                                FRONTEND_TLS_VERSION_MODE_LABELS
                                    .get(self.frontend.tls_version_mode)
                                    .copied()
                                    .unwrap_or(FRONTEND_TLS_VERSION_MODE_LABELS[0]),
                            )
                            .show_ui(ui, |ui| {
                                for (i, &m) in FRONTEND_TLS_VERSION_MODE_LABELS.iter().enumerate() {
                                    ui.selectable_value(&mut self.frontend.tls_version_mode, i, m);
                                }
                            });
                        ui.end_row();
                        ui.label("Cert");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut self.frontend.tls_cert);
                            if ui.small_button("…").clicked() {
                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                    self.frontend.tls_cert = p.display().to_string();
                                }
                            }
                        });
                        ui.end_row();
                        ui.label("Key");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut self.frontend.tls_key);
                            if ui.small_button("…").clicked() {
                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                    self.frontend.tls_key = p.display().to_string();
                                }
                            }
                        });
                        ui.end_row();
                    });
                    if ui.button("Create self-signed TLS cert (DICOMWeb)").clicked() {
                        self.open_cert_dialog(FrontendTlsTarget::DicomWeb);
                    }

                    // Move destinations — only relevant for DIMSE frontend
                    if self.frontend.mode == 0 || self.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("Move destinations").strong());
                        ui.separator();
                        let mut to_remove: Option<usize> = None;
                        for (i, dest) in self.move_destinations.iter_mut().enumerate() {
                            ui.push_id(i, |ui| {
                                egui::Frame::group(ui.style()).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.strong(format!("Destination {}", i + 1));
                                        if ui.small_button("✕ Remove").clicked() {
                                            to_remove = Some(i);
                                        }
                                    });
                                    egui::Grid::new("dest_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                                        ui.label("AE Title");
                                        ui.text_edit_singleline(&mut dest.ae_title);
                                        ui.end_row();
                                        ui.label("Host");
                                        ui.text_edit_singleline(&mut dest.host);
                                        ui.end_row();
                                        ui.label("Port");
                                        ui.text_edit_singleline(&mut dest.port);
                                        ui.end_row();
                                        ui.label("TLS server name");
                                        ui.text_edit_singleline(&mut dest.tls_server_name);
                                        ui.end_row();
                                        ui.label("TLS CA cert");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_ca_cert);
                                            if ui.small_button("…").clicked() {
                                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_ca_cert = p.display().to_string();
                                                }
                                            }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client cert");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_client_cert);
                                            if ui.small_button("…").clicked() {
                                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_client_cert = p.display().to_string();
                                                }
                                            }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client key");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_client_key);
                                            if ui.small_button("…").clicked() {
                                                if let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_client_key = p.display().to_string();
                                                }
                                            }
                                        });
                                        ui.end_row();
                                    });
                                });
                            });
                            ui.add_space(4.0);
                        }
                        if let Some(i) = to_remove {
                            self.move_destinations.remove(i);
                        }
                        if ui.button("+ Add destination").clicked() {
                            self.move_destinations.push(MoveDestEdit::default());
                        }
                    }
                });
            });

        // ── Central panel: Backend + Move destinations + Logging ──────────────
        egui::CentralPanel::default().show_inside(ui, |ui| {
            ui.heading("Backend");
            ui.separator();
            egui::ScrollArea::vertical().id_salt("be_scroll").show(ui, |ui| {
                egui::Grid::new("be_mode_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label("Mode");
                    egui::ComboBox::from_id_salt("be_mode")
                        .selected_text(BACKEND_MODES[self.backend.mode])
                        .show_ui(ui, |ui| {
                            for (i, &m) in BACKEND_MODES.iter().enumerate() {
                                ui.selectable_value(&mut self.backend.mode, i, m);
                            }
                        });
                    ui.end_row();
                });

                ui.add_space(8.0);
                match self.backend.mode {
                    0 => {
                        ui.label(egui::RichText::new("Archive").strong());
                        ui.separator();
                        show_archive(ui, &mut self.archive);
                    }
                    1 => {
                        ui.label(egui::RichText::new("DICOMWeb").strong());
                        ui.separator();
                        show_dw_backend(ui, &mut self.dw_backend);
                    }
                    2 => {
                        ui.label(egui::RichText::new("DIMSE SCU").strong());
                        ui.separator();
                        show_dimse_client(ui, &mut self.dimse_client);
                    }
                    _ => {}
                }

            });
        });

        self.show_cert_dialog(&ctx);
    }
}

fn show_archive(ui: &mut egui::Ui, arc: &mut ArchiveEdit) {
    egui::Grid::new("arc_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Directory");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut arc.dir);
            if ui.small_button("…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_folder() {
                    arc.dir = p.display().to_string();
                }
            }
        });
        ui.end_row();
    });
}

fn show_allowed_callers(ui: &mut egui::Ui, arc: &mut ArchiveEdit) {
    egui::Grid::new("ac_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Accept any AET");
        ui.checkbox(&mut arc.accept_any_aet, "");
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.label("Allowed callers:");
    let mut to_remove: Option<usize> = None;
    for (i, caller) in arc.allowed_callers.iter_mut().enumerate() {
        ui.push_id(i + 10000, |ui| {
            ui.horizontal(|ui| {
                ui.label("IP:");
                ui.add(egui::TextEdit::singleline(&mut caller.ip).desired_width(120.0));
                ui.label("AET:");
                ui.add(egui::TextEdit::singleline(&mut caller.aet).desired_width(120.0));
                if ui.small_button("✕").clicked() {
                    to_remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = to_remove {
        arc.allowed_callers.remove(i);
    }
    if ui.small_button("+ Add caller").clicked() {
        arc.allowed_callers.push(AllowedCallerEdit::default());
    }
}

fn show_dw_backend(ui: &mut egui::Ui, dw: &mut DicomWebBackendEdit) {
    egui::Grid::new("dw_be_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Base URL");
        ui.text_edit_singleline(&mut dw.base_url);
        ui.end_row();
    });
}

fn show_dimse_client(ui: &mut egui::Ui, dc: &mut DimseClientEdit) {
    egui::Grid::new("dc_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Host");
        ui.text_edit_singleline(&mut dc.host);
        ui.end_row();
        ui.label("Port");
        ui.text_edit_singleline(&mut dc.port);
        ui.end_row();
        ui.label("Calling AE Title");
        ui.text_edit_singleline(&mut dc.calling_aet);
        ui.end_row();
        ui.label("Called AE Title");
        ui.text_edit_singleline(&mut dc.called_aet);
        ui.end_row();
        ui.label("Max connections");
        ui.text_edit_singleline(&mut dc.max_connections);
        ui.end_row();
        ui.label("Retrieve method");
        egui::ComboBox::from_id_salt("retrieve_method")
            .selected_text(RETRIEVE_METHODS[dc.retrieve_method])
            .show_ui(ui, |ui| {
                for (i, &m) in RETRIEVE_METHODS.iter().enumerate() {
                    ui.selectable_value(&mut dc.retrieve_method, i, m);
                }
            });
        ui.end_row();
        if dc.retrieve_method == 1 {
            ui.label("Move AET");
            ui.text_edit_singleline(&mut dc.move_aet);
            ui.end_row();
            ui.label("Move port");
            ui.text_edit_singleline(&mut dc.move_port);
            ui.end_row();
        }
        ui.label("TLS server name");
        ui.text_edit_singleline(&mut dc.tls_server_name);
        ui.end_row();
        ui.label("TLS CA cert");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut dc.tls_ca_cert);
            if ui.small_button("…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_file() {
                    dc.tls_ca_cert = p.display().to_string();
                }
            }
        });
        ui.end_row();
        ui.label("TLS client cert");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut dc.tls_client_cert);
            if ui.small_button("…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_file() {
                    dc.tls_client_cert = p.display().to_string();
                }
            }
        });
        ui.end_row();
        ui.label("TLS client key");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut dc.tls_client_key);
            if ui.small_button("…").clicked() {
                if let Some(p) = rfd::FileDialog::new().pick_file() {
                    dc.tls_client_key = p.display().to_string();
                }
            }
        });
        ui.end_row();
    });
}

// ── Entry point ───────────────────────────────────────────────────────────────

fn main() {
    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("dicom-broker config")
            .with_inner_size([1000.0, 700.0]),
        ..Default::default()
    };

    eframe::run_native(
        "dicom-broker config",
        options,
        Box::new(move |_cc| Ok(Box::new(ConfigApp::load(path)))),
    )
    .expect("Failed to start GUI");
}
