#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use dicom_broker::config::{
    self, BackendMode, FrontendMode, FrontendTlsVersionMode, RetrieveMethod,
};
use eframe::egui;
use std::io::Cursor;
use std::net::TcpStream;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::parse_x509_certificate;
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
    path: String,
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
    endpoint: String,
    path: String,
    use_tls: bool,
    tls_server_name: String,
    tls_ca_cert: String,
    tls_client_cert: String,
    tls_client_key: String,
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
    use_tls: bool,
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
    backend_cert_prompt: Option<BackendCertPromptState>,
    status: String,
    status_error: bool,
    dimse_echo_status: String,
    dimse_echo_details: String,
    dicomweb_echo_status: String,
    dicomweb_echo_details: String,
}

const FRONTEND_MODES: &[&str] = &["dimse", "dicom_web", "both"];
const FRONTEND_TLS_VERSION_MODE_LABELS: &[&str] = &[
    "TLS 1.3",
    "TLS 1.3 with fallback 1.2",
    "TLS 1.2",
];
const BACKEND_MODES: &[&str] = &["archive", "dicom_web", "dimse"];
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

#[derive(Clone, Copy)]
enum BackendTlsTarget {
    Dimse,
    DicomWeb,
}

struct BackendCertPromptState {
    target: BackendTlsTarget,
    title: String,
    error: String,
    cert: RetrievedServerCert,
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
            backend_cert_prompt: None,
            status: String::new(),
            status_error: false,
            dimse_echo_status: String::new(),
            dimse_echo_details: String::new(),
            dicomweb_echo_status: String::new(),
            dicomweb_echo_details: String::new(),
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
                self.frontend.path = cfg.frontend.dicomweb
                    .as_ref().map(|c| c.path.clone()).unwrap_or_else(|| "/dicomweb".to_string());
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
                let (dw_endpoint, dw_path) = cfg
                    .dicomweb
                    .as_ref()
                    .map(|c| split_dicomweb_base_url(&c.base_url))
                    .unwrap_or_else(|| (String::new(), String::new()));
                self.dw_backend.endpoint = dw_endpoint;
                self.dw_backend.path = dw_path;
                self.dw_backend.use_tls = cfg
                    .dicomweb
                    .as_ref()
                    .map(|c| c.use_tls_enabled())
                    .unwrap_or(false);
                self.dw_backend.tls_server_name = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.tls_server_name.clone())
                    .unwrap_or_default();
                self.dw_backend.tls_ca_cert = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.tls_ca_cert.as_ref().map(|p| p.display().to_string()))
                    .unwrap_or_default();
                self.dw_backend.tls_client_cert = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.tls_client_cert.as_ref().map(|p| p.display().to_string()))
                    .unwrap_or_default();
                self.dw_backend.tls_client_key = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.tls_client_key.as_ref().map(|p| p.display().to_string()))
                    .unwrap_or_default();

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
                    self.dimse_client.use_tls = dc.use_tls_enabled();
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
                self.dimse_echo_status.clear();
                self.dimse_echo_details.clear();
                self.dicomweb_echo_status.clear();
                self.dicomweb_echo_details.clear();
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
                let dw = t["dicom_web"].or_insert(Item::Table(Table::new()));
                let dt = dw.as_table_mut().unwrap();
                dt["bind_addr"] = value(self.frontend.bind_addr.trim());
                let dicomweb_path = {
                    let trimmed = self.frontend.path.trim();
                    if trimmed.is_empty() { "/dicomweb" } else { trimmed }
                };
                dt["path"] = value(dicomweb_path);
            } else {
                t.remove("dicom_web");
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
                let dw = doc["dicom_web"].or_insert(Item::Table(Table::new()));
                let t = dw.as_table_mut().unwrap();
                let normalized_endpoint = match normalize_dicomweb_endpoint(&self.dw_backend) {
                    Ok(v) => v,
                    Err(_) => self.dw_backend.endpoint.trim().to_string(),
                };
                let base_url = compose_dicomweb_base_url(&normalized_endpoint, &self.dw_backend.path);
                t["base_url"] = value(base_url);
                t["use_tls"] = value(self.dw_backend.use_tls);
                if self.dw_backend.use_tls {
                    set_optional_str(t, "tls_server_name", &self.dw_backend.tls_server_name);
                    set_optional_str(t, "tls_ca_cert", &self.dw_backend.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.dw_backend.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.dw_backend.tls_client_key);
                } else {
                    t.remove("tls_server_name");
                    t.remove("tls_ca_cert");
                    t.remove("tls_client_cert");
                    t.remove("tls_client_key");
                }
            }
            _ => { doc.remove("dicom_web"); }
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
                t["use_tls"] = value(self.dimse_client.use_tls);
                set_optional_str(t, "move_aet", &self.dimse_client.move_aet);
                if let Ok(p) = self.dimse_client.move_port.trim().parse::<i64>() {
                    t["move_port"] = value(p);
                } else {
                    t.remove("move_port");
                }
                if self.dimse_client.use_tls {
                    let tls_server_name = if self.dimse_client.tls_server_name.trim().is_empty() {
                        self.dimse_client.host.trim()
                    } else {
                        self.dimse_client.tls_server_name.trim()
                    };
                    set_optional_str(t, "tls_server_name", tls_server_name);
                    set_optional_str(t, "tls_ca_cert", &self.dimse_client.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.dimse_client.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.dimse_client.tls_client_key);
                } else {
                    t.remove("tls_server_name");
                    t.remove("tls_ca_cert");
                    t.remove("tls_client_cert");
                    t.remove("tls_client_key");
                }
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

    fn run_dimse_echo(&mut self) {
        self.backend_cert_prompt = None;
        match dimse_echo_from_edit(&self.dimse_client) {
            Ok(()) => {
                self.dimse_echo_status = "DIMSE echo succeeded".to_string();
                self.dimse_echo_details = "C-ECHO-RSP status: 0x0000".to_string();
                self.status = self.dimse_echo_status.clone();
                self.status_error = false;
            }
            Err(e) => {
                self.dimse_echo_status = "DIMSE echo failed".to_string();
                self.dimse_echo_details = e.to_string();
                self.status = format!("DIMSE echo failed: {e}");
                self.status_error = true;
                if self.dimse_client.use_tls && self.dimse_client.tls_ca_cert.trim().is_empty() {
                    if let Ok(cert) = retrieve_dimse_server_cert(&self.dimse_client) {
                        self.backend_cert_prompt = Some(BackendCertPromptState {
                            target: BackendTlsTarget::Dimse,
                            title: "Untrusted DIMSE TLS certificate".to_string(),
                            error: e,
                            cert,
                        });
                    }
                }
            }
        }
    }

    fn run_dicomweb_echo(&mut self) {
        self.backend_cert_prompt = None;
        match dicomweb_echo_from_edit(&self.dw_backend) {
            Ok((endpoint, status, used_fallback)) => {
                self.dicomweb_echo_status = "DICOMWeb echo succeeded".to_string();
                self.dicomweb_echo_details = if used_fallback {
                    format!("Fallback HEAD succeeded: endpoint={endpoint}, status={status}")
                } else {
                    format!("/health succeeded: endpoint={endpoint}, status={status}")
                };
                self.status = self.dicomweb_echo_status.clone();
                self.status_error = false;
            }
            Err(e) => {
                self.dicomweb_echo_status = "DICOMWeb echo failed".to_string();
                self.dicomweb_echo_details = e.to_string();
                self.status = format!("DICOMWeb echo failed: {e}");
                self.status_error = true;
                if self.dw_backend.use_tls && self.dw_backend.tls_ca_cert.trim().is_empty() {
                    if let Ok(cert) = retrieve_dicomweb_server_cert(&self.dw_backend) {
                        self.backend_cert_prompt = Some(BackendCertPromptState {
                            target: BackendTlsTarget::DicomWeb,
                            title: "Untrusted DICOMWeb TLS certificate".to_string(),
                            error: e,
                            cert,
                        });
                    }
                }
            }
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

    fn show_backend_cert_prompt_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.backend_cert_prompt.is_some();
        let mut trust_clicked = false;
        let mut cancel_clicked = false;

        if let Some(prompt) = self.backend_cert_prompt.as_ref() {
            egui::Window::new(prompt.title.as_str())
                .collapsible(false)
                .resizable(true)
                .default_width(680.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.colored_label(
                        egui::Color32::DARK_RED,
                        "TLS connection failed and no CA certificate is configured.",
                    );
                    ui.label("Review the server certificate and choose whether to trust it.");
                    ui.separator();
                    ui.label(format!("Connection target: {}:{}", prompt.cert.host, prompt.cert.port));
                    ui.label(format!("Subject: {}", prompt.cert.subject));
                    ui.label(format!("Issuer: {}", prompt.cert.issuer));
                    ui.label(format!("Serial: {}", prompt.cert.serial));
                    ui.label(format!("Valid from: {}", prompt.cert.not_before));
                    ui.label(format!("Valid to: {}", prompt.cert.not_after));
                    if !prompt.cert.sans.is_empty() {
                        ui.label(format!("SANs: {}", prompt.cert.sans.join(", ")));
                    }
                    ui.add_space(4.0);
                    ui.collapsing("Echo failure details", |ui| {
                        ui.label(&prompt.error);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Trust & retry").clicked() {
                            trust_clicked = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                    });
                });
        }

        if trust_clicked {
            if let Some(prompt) = self.backend_cert_prompt.take() {
                match persist_backend_trusted_ca(
                    self.config_path.parent().unwrap_or_else(|| Path::new(".")),
                    prompt.target,
                    &prompt.cert.chain_der,
                ) {
                    Ok(path) => {
                        match prompt.target {
                            BackendTlsTarget::Dimse => {
                                self.dimse_client.tls_ca_cert = path.display().to_string();
                                self.dimse_client.use_tls = true;
                                if self.dimse_client.tls_server_name.trim().is_empty() {
                                    self.dimse_client.tls_server_name = prompt.cert.server_name_hint.clone();
                                }
                                self.run_dimse_echo();
                            }
                            BackendTlsTarget::DicomWeb => {
                                self.dw_backend.tls_ca_cert = path.display().to_string();
                                self.dw_backend.use_tls = true;
                                if self.dw_backend.tls_server_name.trim().is_empty() {
                                    self.dw_backend.tls_server_name = prompt.cert.server_name_hint.clone();
                                }
                                if let Ok(Some(rewritten_endpoint)) = apply_dicomweb_dns_san_fallback(
                                    &self.dw_backend.endpoint,
                                    &prompt.cert.sans,
                                ) {
                                    self.dw_backend.endpoint = rewritten_endpoint;
                                }
                                self.run_dicomweb_echo();
                            }
                        }
                        self.status = format!("Trusted server certificate: {}", path.display());
                        self.status_error = false;
                    }
                    Err(e) => {
                        self.status = format!("Failed to trust certificate: {e}");
                        self.status_error = true;
                    }
                }
            }
            return;
        }

        if cancel_clicked || !open {
            self.backend_cert_prompt = None;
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

fn parse_ymd_date(input: &str, field_name: &str) -> Result<Option<::time::OffsetDateTime>, String> {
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

    let month = ::time::Month::try_from(month)
        .map_err(|_| format!("{field_name} has invalid month"))?;
    let date = ::time::Date::from_calendar_date(year, month, day)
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

#[derive(Clone)]
struct RetrievedServerCert {
    host: String,
    port: u16,
    server_name_hint: String,
    subject: String,
    issuer: String,
    serial: String,
    not_before: String,
    not_after: String,
    sans: Vec<String>,
    chain_der: Vec<Vec<u8>>,
}

#[derive(Debug)]
struct NoCertificateVerification;

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

fn retrieve_dimse_server_cert(dc: &DimseClientEdit) -> Result<RetrievedServerCert, String> {
    let host = dc.host.trim();
    if host.is_empty() {
        return Err("DIMSE host is required".to_string());
    }
    let port = dc
        .port
        .trim()
        .parse::<u16>()
        .map_err(|_| "Invalid DIMSE port".to_string())?;
    let server_name = if dc.tls_server_name.trim().is_empty() {
        host.to_string()
    } else {
        dc.tls_server_name.trim().to_string()
    };

    build_retrieved_server_cert(host, port, &server_name)
}

fn retrieve_dicomweb_server_cert(dw: &DicomWebBackendEdit) -> Result<RetrievedServerCert, String> {
    let endpoint = normalize_dicomweb_endpoint(dw)?;
    let (host, port) = extract_https_host_port(&endpoint)?;
    let server_name = if dw.tls_server_name.trim().is_empty() {
        host.clone()
    } else {
        dw.tls_server_name.trim().to_string()
    };

    build_retrieved_server_cert(&host, port, &server_name)
}

fn build_retrieved_server_cert(host: &str, port: u16, server_name: &str) -> Result<RetrievedServerCert, String> {
    let chain_der = fetch_server_cert_chain(host, port, server_name)?;
    let leaf = chain_der
        .first()
        .ok_or_else(|| "No server certificate received".to_string())?;

    let (_, cert) = parse_x509_certificate(leaf)
        .map_err(|e| format!("Failed to parse server certificate: {e}"))?;

    let sans = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::DNSName(name) => Some(format!("DNS:{name}")),
                    GeneralName::IPAddress(bytes) => match bytes.len() {
                        4 => Some(format!("IP:{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])),
                        16 => {
                            let mut b = [0u8; 16];
                            b.copy_from_slice(bytes);
                            Some(format!("IP:{}", std::net::Ipv6Addr::from(b)))
                        }
                        _ => None,
                    },
                    GeneralName::URI(uri) => Some(format!("URI:{uri}")),
                    GeneralName::RFC822Name(name) => Some(format!("EMAIL:{name}")),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let server_name_hint = sans
        .iter()
        .find_map(|entry| entry.strip_prefix("DNS:").map(|s| s.to_string()))
        .unwrap_or_else(|| server_name.to_string());

    Ok(RetrievedServerCert {
        host: host.to_string(),
        port,
        server_name_hint,
        subject: format!("{}", cert.subject()),
        issuer: format!("{}", cert.issuer()),
        serial: cert.raw_serial_as_string(),
        not_before: cert
            .validity()
            .not_before
            .to_rfc2822()
            .unwrap_or_else(|_| cert.validity().not_before.to_string()),
        not_after: cert
            .validity()
            .not_after
            .to_rfc2822()
            .unwrap_or_else(|_| cert.validity().not_after.to_string()),
        sans,
        chain_der,
    })
}

fn extract_https_host_port(base_url: &str) -> Result<(String, u16), String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err("DICOMWeb base URL is required".to_string());
    }

    let mut parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("Invalid DICOMWeb base URL: {e}"))?;

    if parsed.scheme() == "http" {
        parsed
            .set_scheme("https")
            .map_err(|_| "Failed to switch URL scheme to https".to_string())?;
    }

    if parsed.scheme() != "https" {
        return Err("TLS certificate retrieval requires an http(s) base URL".to_string());
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "DICOMWeb URL is missing host".to_string())?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    Ok((host, port))
}

fn fetch_server_cert_chain(host: &str, port: u16, server_name: &str) -> Result<Vec<Vec<u8>>, String> {
    let addr = format!("{host}:{port}");
    let mut socket = TcpStream::connect(&addr)
        .map_err(|e| format!("TLS probe connect failed to {addr}: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("Cannot set read timeout: {e}"))?;
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("Cannot set write timeout: {e}"))?;

    let config = rustls::ClientConfig::builder_with_protocol_versions(&[
        &rustls::version::TLS13,
        &rustls::version::TLS12,
    ])
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
    .with_no_client_auth();

    let server_name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|_| format!("Invalid TLS server name: {server_name}"))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("TLS client initialization failed: {e}"))?;

    while conn.is_handshaking() {
        conn.complete_io(&mut socket)
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
    }

    let certs = conn
        .peer_certificates()
        .ok_or_else(|| "Server did not provide certificate chain".to_string())?;
    Ok(certs.iter().map(|c| c.as_ref().to_vec()).collect())
}

fn persist_backend_trusted_ca(
    base_dir: &Path,
    target: BackendTlsTarget,
    chain_der: &[Vec<u8>],
) -> Result<PathBuf, String> {
    if chain_der.is_empty() {
        return Err("No certificates to persist".to_string());
    }

    let file_name = match target {
        BackendTlsTarget::Dimse => "dimse-backend-trusted-ca.pem",
        BackendTlsTarget::DicomWeb => "dicomweb-backend-trusted-ca.pem",
    };
    let path = base_dir.join(file_name);

    let mut pem = String::new();
    for der in chain_der {
        pem.push_str(&der_to_pem(der));
    }

    std::fs::write(&path, pem)
        .map_err(|e| format!("Failed to write trusted certificate file {}: {e}", path.display()))?;

    Ok(path)
}

fn der_to_pem(der: &[u8]) -> String {
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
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
                        egui::Grid::new("fe_dw_grid").num_columns(2).spacing([8.0, 8.0]).show(ui, |ui| {
                            ui.label("Bind + path");
                            ui.horizontal(|ui| {
                                ui.text_edit_singleline(&mut self.frontend.bind_addr);
                                ui.label("Path");
                                ui.text_edit_singleline(&mut self.frontend.path);
                            });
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
                        if show_dw_backend(ui, &mut self.dw_backend) {
                            self.run_dicomweb_echo();
                        }
                        if !self.dicomweb_echo_status.is_empty() {
                            let color = if self.dicomweb_echo_status.contains("failed") {
                                egui::Color32::RED
                            } else {
                                egui::Color32::GREEN
                            };
                            ui.colored_label(color, &self.dicomweb_echo_status);
                            if !self.dicomweb_echo_details.is_empty() {
                                egui::CollapsingHeader::new("DICOMWeb echo details")
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        ui.label(&self.dicomweb_echo_details);
                                    });
                            }
                        }
                    }
                    2 => {
                        ui.label(egui::RichText::new("DIMSE SCU").strong());
                        ui.separator();
                        if show_dimse_client(ui, &mut self.dimse_client) {
                            self.run_dimse_echo();
                        }
                        if !self.dimse_echo_status.is_empty() {
                            let color = if self.dimse_echo_status.contains("failed") {
                                egui::Color32::RED
                            } else {
                                egui::Color32::GREEN
                            };
                            ui.colored_label(color, &self.dimse_echo_status);
                            if !self.dimse_echo_details.is_empty() {
                                egui::CollapsingHeader::new("DIMSE echo details")
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        ui.label(&self.dimse_echo_details);
                                    });
                            }
                        }
                    }
                    _ => {}
                }

            });
        });

        self.show_cert_dialog(&ctx);
        self.show_backend_cert_prompt_dialog(&ctx);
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

fn show_dw_backend(ui: &mut egui::Ui, dw: &mut DicomWebBackendEdit) -> bool {
    let mut echo_clicked = false;
    egui::Grid::new("dw_be_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Endpoint + path");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dw.endpoint)
                    .desired_width(240.0)
                    .hint_text("https://127.0.0.1:5136"),
            );
            ui.label("Path");
            ui.add(
                egui::TextEdit::singleline(&mut dw.path)
                    .desired_width(180.0)
                    .hint_text("/dicomweb"),
            );
        });
        ui.end_row();
        ui.label("Use TLS");
        ui.checkbox(&mut dw.use_tls, "HTTPS + certificate validation");
        ui.end_row();
        if dw.use_tls {
            ui.label("TLS server name");
            ui.text_edit_singleline(&mut dw.tls_server_name);
            ui.end_row();
            ui.label("TLS CA cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_ca_cert);
                if ui.small_button("...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_ca_cert = p.display().to_string();
                    }
                }
            });
            ui.end_row();
            ui.label("TLS client cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_client_cert);
                if ui.small_button("...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_client_cert = p.display().to_string();
                    }
                }
            });
            ui.end_row();
            ui.label("TLS client key");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_client_key);
                if ui.small_button("...").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_client_key = p.display().to_string();
                    }
                }
            });
            ui.end_row();
        }
        ui.label("");
        if ui.button("Echo").clicked() {
            echo_clicked = true;
        }
        ui.end_row();
    });
    echo_clicked
}

fn show_dimse_client(ui: &mut egui::Ui, dc: &mut DimseClientEdit) -> bool {
    let mut echo_clicked = false;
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
        ui.label("Use TLS");
        ui.checkbox(&mut dc.use_tls, "DICOM-TLS");
        ui.end_row();
        if dc.use_tls {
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
        }
        ui.label("");
        if ui.button("Echo").clicked() {
            echo_clicked = true;
        }
        ui.end_row();
    });
    echo_clicked
}

fn dimse_echo_from_edit(dc: &DimseClientEdit) -> std::result::Result<(), String> {
    let host = dc.host.trim();
    if host.is_empty() {
        return Err("DIMSE host is required".to_string());
    }
    let port: u16 = dc
        .port
        .trim()
        .parse()
        .map_err(|_| "Invalid DIMSE port".to_string())?;
    let calling = dc.calling_aet.trim();
    let called = dc.called_aet.trim();
    if calling.is_empty() || called.is_empty() {
        return Err("Calling/Called AE titles are required".to_string());
    }

    let addr = format!("{}:{}", host, port);
    let mut options = dicom_ul::ClientAssociationOptions::new()
        .calling_ae_title(calling)
        .called_ae_title(called)
        .connection_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .with_presentation_context("1.2.840.10008.1.1", vec!["1.2.840.10008.1.2", "1.2.840.10008.1.2.1"]);

    if dc.use_tls {
        let tls = build_gui_dimse_tls(dc)?;
        let server_name = if dc.tls_server_name.trim().is_empty() {
            host
        } else {
            dc.tls_server_name.trim()
        };
        options = options
            .tls_config(tls)
            .server_name(server_name);
        let mut assoc = options
            .establish_tls(addr)
            .map_err(|e| format!("Failed to establish DIMSE-TLS association: {e}"))?;
        execute_dimse_cecho(&mut assoc)?;
        assoc
            .release()
            .map_err(|e| format!("Failed to release DIMSE association: {e}"))?;
        return Ok(());
    }

    let mut assoc = options
        .establish(addr)
        .map_err(|e| format!("Failed to establish DIMSE association: {e}"))?;
    execute_dimse_cecho(&mut assoc)?;
    assoc
        .release()
        .map_err(|e| format!("Failed to release DIMSE association: {e}"))?;
    Ok(())
}

fn execute_dimse_cecho<S>(assoc: &mut dicom_ul::ClientAssociation<S>) -> std::result::Result<(), String>
where
    S: std::io::Read + std::io::Write + dicom_ul::association::CloseSocket,
{
    let pc_id = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == "1.2.840.10008.1.1")
        .map(|pc| pc.id)
        .ok_or_else(|| "No accepted verification presentation context".to_string())?;

    let cmd = build_cecho_rq_command(1);
    assoc
        .send(&dicom_ul::pdu::Pdu::PData {
            data: vec![dicom_ul::pdu::PDataValue {
                presentation_context_id: pc_id,
                value_type: dicom_ul::pdu::PDataValueType::Command,
                is_last: true,
                data: cmd,
            }],
        })
        .map_err(|e| format!("Failed to send C-ECHO-RQ: {e}"))?;

    let mut rsp_cmd = Vec::new();
    loop {
        match assoc
            .receive()
            .map_err(|e| format!("Failed to receive C-ECHO response: {e}"))?
        {
            dicom_ul::pdu::Pdu::PData { data } => {
                for item in data {
                    if item.value_type == dicom_ul::pdu::PDataValueType::Command {
                        rsp_cmd.extend_from_slice(&item.data);
                        if item.is_last {
                            let status = parse_dimse_status(&rsp_cmd)?;
                            if status != 0x0000 {
                                return Err(format!("C-ECHO failed with status 0x{status:04X}"));
                            }
                            return Ok(());
                        }
                    }
                }
            }
            _ => return Err("Unexpected PDU while waiting for C-ECHO-RSP".to_string()),
        }
    }
}

fn build_cecho_rq_command(msg_id: u16) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, "1.2.840.10008.1.1"));
    tail.extend(encode_us_elem(0x0000, 0x0100, 0x0030));
    tail.extend(encode_us_elem(0x0000, 0x0110, msg_id));
    tail.extend(encode_us_elem(0x0000, 0x0800, 0x0101));

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

fn parse_dimse_status(data: &[u8]) -> std::result::Result<u16, String> {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let group = u16::from_le_bytes([data[pos], data[pos + 1]]);
        let element = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
        let len = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]) as usize;
        pos += 8;
        if pos + len > data.len() {
            return Err("Malformed DIMSE command response".to_string());
        }
        if group == 0x0000 && element == 0x0900 && len >= 2 {
            return Ok(u16::from_le_bytes([data[pos], data[pos + 1]]));
        }
        pos += len;
    }
    Err("C-ECHO response did not contain Status (0000,0900)".to_string())
}

fn encode_us_elem(group: u16, element: u16, value: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10);
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

fn encode_ul_elem(group: u16, element: u16, value: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12);
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&4u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

fn encode_ui_elem(group: u16, element: u16, value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    if bytes.len() % 2 != 0 {
        bytes.push(0);
    }
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&element.to_le_bytes());
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&bytes);
    buf
}

fn build_gui_dimse_tls(dc: &DimseClientEdit) -> std::result::Result<std::sync::Arc<rustls::ClientConfig>, String> {
    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        root_store.add(cert).ok();
    }

    if !dc.tls_ca_cert.trim().is_empty() {
        let ca_path = Path::new(dc.tls_ca_cert.trim());
        let pem = std::fs::read(ca_path)
            .map_err(|e| format!("Cannot read CA cert {}: {e}", ca_path.display()))?;
        let certs: std::result::Result<Vec<_>, _> = rustls_pemfile::certs(&mut Cursor::new(pem)).collect();
        let certs = certs
            .map_err(|e| format!("Invalid CA cert {}: {e}", ca_path.display()))?;
        for cert in certs {
            root_store
                .add(cert)
                .map_err(|e| format!("Invalid CA cert {}: {e}", ca_path.display()))?;
        }
    }

    let builder = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(root_store);

    let config = if !dc.tls_client_cert.trim().is_empty() && !dc.tls_client_key.trim().is_empty() {
        let cert_path = Path::new(dc.tls_client_cert.trim());
        let key_path = Path::new(dc.tls_client_key.trim());
        let cert_pem = std::fs::read(cert_path)
            .map_err(|e| format!("Cannot read client cert {}: {e}", cert_path.display()))?;
        let certs: std::result::Result<Vec<_>, _> = rustls_pemfile::certs(&mut Cursor::new(cert_pem)).collect();
        let certs = certs
            .map_err(|e| format!("Invalid client cert {}: {e}", cert_path.display()))?;
        let key_pem = std::fs::read(key_path)
            .map_err(|e| format!("Cannot read client key {}: {e}", key_path.display()))?;
        let key = rustls_pemfile::private_key(&mut Cursor::new(key_pem))
            .map_err(|e| format!("Cannot parse client key {}: {e}", key_path.display()))?
            .ok_or_else(|| "No private key found in client key file".to_string())?;
        builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| format!("Invalid client cert/key pair: {e}"))?
    } else {
        builder.with_no_client_auth()
    };

    Ok(std::sync::Arc::new(config))
}

fn dicomweb_echo_from_edit(
    dw: &DicomWebBackendEdit,
) -> std::result::Result<(String, String, bool), String> {
    let endpoint = normalize_dicomweb_endpoint(dw)?;
    if endpoint.is_empty() {
        return Err("DICOMWeb endpoint is required".to_string());
    }
    let base = compose_dicomweb_base_url(&endpoint, &dw.path);

    let client = build_gui_dicomweb_client(dw)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Cannot create async runtime: {e}"))?;

    rt.block_on(async {
        let health_url = format!("{}/health", endpoint);
        let health_resp = client
            .get(&health_url)
            .send()
            .await
            .map_err(|e| format!("DICOMWeb /health request failed: {e}"))?;

        if health_resp.status().is_success() {
            return Ok((health_url, health_resp.status().to_string(), false));
        }

        let head_resp = client
            .head(&base)
            .send()
            .await
            .map_err(|e| format!("DICOMWeb HEAD request failed: {e}"))?;

        if !head_resp.status().is_success() {
            return Err(format!(
                "DICOMWeb echo failed: /health status={}, HEAD status={}",
                health_resp.status(),
                head_resp.status()
            ));
        }

        Ok((base.to_string(), head_resp.status().to_string(), true))
    })
}

fn build_gui_dicomweb_client(dw: &DicomWebBackendEdit) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::ClientBuilder::new()
        .tls_backend_native()
        .timeout(Duration::from_secs(15));

    if dw.use_tls {
        builder = builder.https_only(true);
    }

    if dw.use_tls && !dw.tls_ca_cert.trim().is_empty() {
        let ca_path = Path::new(dw.tls_ca_cert.trim());
        let roots = load_gui_reqwest_root_certificates(ca_path)?;
        if !roots.is_empty() {
            builder = builder.tls_certs_merge(roots);
        }
    }

    if dw.use_tls && !dw.tls_client_cert.trim().is_empty() && !dw.tls_client_key.trim().is_empty() {
        let cert_path = Path::new(dw.tls_client_cert.trim());
        let key_path = Path::new(dw.tls_client_key.trim());
        let mut pem = std::fs::read(cert_path)
            .map_err(|e| format!("Cannot read TLS client cert {}: {e}", cert_path.display()))?;
        pem.extend_from_slice(
            &std::fs::read(key_path)
                .map_err(|e| format!("Cannot read TLS client key {}: {e}", key_path.display()))?,
        );
        let identity = reqwest::Identity::from_pem(&pem)
            .map_err(|e| format!("Invalid TLS client identity: {e}"))?;
        builder = builder.identity(identity);
    }

    if dw.use_tls && !dw.tls_server_name.trim().is_empty() {
        // reqwest does not currently expose explicit SNI override in ClientBuilder.
    }

    builder
        .build()
        .map_err(|e| format!("Failed to build DICOMWeb client: {e}"))
}

fn load_gui_reqwest_root_certificates(path: &Path) -> Result<Vec<reqwest::Certificate>, String> {
    let pem = std::fs::read(path)
        .map_err(|e| format!("Cannot read TLS CA cert {}: {e}", path.display()))?;
    let certs: std::result::Result<Vec<_>, _> = rustls_pemfile::certs(&mut Cursor::new(pem)).collect();
    let certs = certs
        .map_err(|e| format!("Invalid TLS CA cert {}: {e}", path.display()))?;

    let mut roots = Vec::new();
    for cert in certs {
        match reqwest::Certificate::from_der(cert.as_ref()) {
            Ok(root) => roots.push(root),
            Err(e) => {
                eprintln!(
                    "[TLS] skipped invalid GUI CA cert while loading reqwest roots from {}: {e}",
                    path.display()
                );
            }
        }
    }
    Ok(roots)
}

fn normalize_dicomweb_endpoint(dw: &DicomWebBackendEdit) -> Result<String, String> {
    let endpoint = dw.endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        return Ok(String::new());
    }

    if !dw.use_tls {
        return Ok(endpoint.to_string());
    }

    let mut url = reqwest::Url::parse(endpoint)
        .map_err(|e| format!("Invalid DICOMWeb endpoint: {e}"))?;
    if url.scheme() == "http" {
        url
            .set_scheme("https")
            .map_err(|_| "Failed to switch DICOMWeb URL scheme to https".to_string())?;
    }
    if url.scheme() != "https" {
        return Err("Use TLS is enabled, but base URL is not http(s)".to_string());
    }
    Ok(url.to_string().trim_end_matches('/').to_string())
}

fn normalize_backend_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };

    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    normalized
}

fn compose_dicomweb_base_url(endpoint: &str, path: &str) -> String {
    let endpoint = endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        return String::new();
    }

    let path = normalize_backend_path(path);
    if path.is_empty() {
        endpoint.to_string()
    } else {
        format!("{endpoint}{path}")
    }
}

fn apply_dicomweb_dns_san_fallback(endpoint: &str, sans: &[String]) -> Result<Option<String>, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut url = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("Invalid DICOMWeb endpoint {trimmed}: {e}"))?;
    let Some(host) = url.host_str() else {
        return Ok(None);
    };
    if host.parse::<IpAddr>().is_err() || url.scheme() != "https" {
        return Ok(None);
    }

    let Some(dns_name) = sans.iter().find_map(|entry| entry.strip_prefix("DNS:")) else {
        return Ok(None);
    };

    url.set_host(Some(dns_name))
        .map_err(|_| format!("Invalid DNS SAN host: {dns_name}"))?;
    let rewritten = url.to_string().trim_end_matches('/').to_string();
    if rewritten == trimmed {
        Ok(None)
    } else {
        Ok(Some(rewritten))
    }
}

fn split_dicomweb_base_url(base_url: &str) -> (String, String) {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }

    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return (trimmed.to_string(), String::new());
    };

    let mut endpoint = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        endpoint.push(':');
        endpoint.push_str(&port.to_string());
    }

    let path = normalize_backend_path(url.path());
    let path = if path == "/" { String::new() } else { path };
    (endpoint, path)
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
