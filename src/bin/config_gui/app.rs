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
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use dicom_gateway::config::{self, BackendMode, FhirMode, FrontendClientAuthMode, FrontendMode, FrontendTlsVersionMode, RetrieveMethod};
use toml_edit::{value, Array, DocumentMut, Item, Table};
use super::models::*;
use super::utils::{
    set_optional_int, set_optional_str, extract_host_from_bind_addr, merge_csv_values,
    create_self_signed_cert_and_key, normalize_dicomweb_endpoint, compose_dicomweb_base_url,
    split_dicomweb_base_url,
};
use super::cert_retrieve::{retrieve_dimse_server_cert, retrieve_dicomweb_server_cert, retrieve_fhir_server_cert, retrieve_fhir_oauth_cert};
use super::echo::{dimse_echo_from_edit, dicomweb_echo_from_edit, fhir_echo_from_url, fhir_oauth_echo_from_url};

impl ConfigApp {
    pub fn load(path: PathBuf) -> Self {
        let mut app = Self {
            config_path: path.clone(),
            startup_files: None,
            scp: ScpEdit::default(),
            frontend: FrontendEdit::default(),
            fhir: FhirEdit { path: "/fhir".into(), dicomweb_host: "localhost".into(), ..Default::default() },
            backend: BackendEdit::default(),
            dw_backend: DicomWebBackendEdit::default(),
            archive: ArchiveEdit {
                accept_any_aet: true,
                allow_delete: true,
                changes: true,
                changes_retain: "100000".to_string(),
                ..Default::default()
            },
            dimse_client: DimseClientEdit {
                max_connections: "10".into(),
                acquire_timeout_secs: "300".into(),
                ..Default::default()
            },
            move_destinations: vec![],
            log: LogEdit { level: 2, ..Default::default() },
            auth: AuthEdit::default(),
            token_dialog: None,
            cert_dialog: None,
            backend_cert_prompt: None,
            status: String::new(),
            status_error: false,
            dimse_echo_status: String::new(),
            dimse_echo_details: String::new(),
            dicomweb_echo_status: String::new(),
            dicomweb_echo_details: String::new(),
            fhir_echo_status: String::new(),
            fhir_oauth_echo_status: String::new(),
        };
        app.reload();
        app
    }

    pub fn for_selection(files: Vec<PathBuf>) -> Self {
        Self {
            config_path: PathBuf::from("config.toml"),
            startup_files: Some(files),
            scp: ScpEdit::default(),
            frontend: FrontendEdit::default(),
            fhir: FhirEdit { path: "/fhir".into(), dicomweb_host: "localhost".into(), ..Default::default() },
            backend: BackendEdit::default(),
            dw_backend: DicomWebBackendEdit::default(),
            archive: ArchiveEdit {
                accept_any_aet: true,
                allow_delete: true,
                changes: true,
                changes_retain: "100000".to_string(),
                ..Default::default()
            },
            dimse_client: DimseClientEdit {
                max_connections: "10".into(),
                acquire_timeout_secs: "300".into(),
                ..Default::default()
            },
            move_destinations: vec![],
            log: LogEdit { level: 2, ..Default::default() },
            auth: AuthEdit::default(),
            token_dialog: None,
            cert_dialog: None,
            backend_cert_prompt: None,
            status: String::new(),
            status_error: false,
            dimse_echo_status: String::new(),
            dimse_echo_details: String::new(),
            dicomweb_echo_status: String::new(),
            dicomweb_echo_details: String::new(),
            fhir_echo_status: String::new(),
            fhir_oauth_echo_status: String::new(),
        }
    }

    pub fn reload(&mut self) {
        match config::load(&self.config_path) {
            Ok(cfg) => {
                // SCP (nested under frontend)
                self.scp.ae_title = cfg.frontend.scp.ae_title.clone();
                self.scp.host = cfg.frontend.scp.host.clone();
                self.scp.port = cfg.frontend.scp.port.to_string();
                self.scp.max_pdu = cfg.frontend.scp.max_pdu_length.to_string();
                self.scp.max_assoc = cfg.frontend.scp.max_associations.to_string();
                self.scp.max_assoc_per_peer = cfg.frontend.scp.max_associations_per_peer
                    .map(|n| n.to_string()).unwrap_or_default();
                self.scp.idle_timeout_secs = cfg.frontend.scp.idle_timeout_secs.to_string();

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
                self.frontend.max_concurrent_requests = cfg.frontend.dicomweb
                    .as_ref().map(|c| c.max_concurrent_requests.to_string())
                    .unwrap_or_else(|| "100".to_string());
                self.frontend.max_concurrent_requests_per_client = cfg.frontend.dicomweb
                    .as_ref().and_then(|c| c.max_concurrent_requests_per_client.map(|n| n.to_string()))
                    .unwrap_or_default();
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
                self.frontend.tls_client_ca = cfg.frontend.tls_client_ca
                    .as_ref().map(|p| p.display().to_string()).unwrap_or_default();
                let client_auth_index = |m: FrontendClientAuthMode| match m {
                    FrontendClientAuthMode::Off => 0,
                    FrontendClientAuthMode::Optional => 1,
                    FrontendClientAuthMode::Required => 2,
                };
                self.frontend.tls_client_auth_dimse =
                    client_auth_index(cfg.frontend.tls_client_auth_dimse);
                self.frontend.tls_client_auth_dicomweb =
                    client_auth_index(cfg.frontend.tls_client_auth_dicomweb);

                // FHIR (unified)
                if let Some(fhir) = &cfg.fhir {
                    self.fhir.enabled = true;
                    self.fhir.mode = match fhir.mode {
                        FhirMode::Local => 0,
                        FhirMode::Remote => 1,
                    };
                    self.fhir.path = fhir.path.clone();
                    self.fhir.dicomweb_host = fhir.dicomweb_endpoint_url
                        .as_deref()
                        .map(|url| {
                            url.trim_start_matches("https://")
                                .trim_start_matches("http://")
                                .split('/').next().unwrap_or("")
                                .split(':').next().unwrap_or("localhost")
                                .to_string()
                        })
                        .unwrap_or_else(|| "localhost".into());
                    self.fhir.endpoint = fhir.endpoint.clone().unwrap_or_default();
                    self.fhir.tls_ca_cert = fhir.tls_ca_cert.as_ref()
                        .map(|p| p.display().to_string()).unwrap_or_default();
                    self.fhir.tls_client_cert = fhir.tls_client_cert.as_ref()
                        .map(|p| p.display().to_string()).unwrap_or_default();
                    self.fhir.tls_client_key = fhir.tls_client_key.as_ref()
                        .map(|p| p.display().to_string()).unwrap_or_default();
                    if let Some(oauth) = &fhir.oauth {
                        self.fhir.oauth_enabled = true;
                        self.fhir.token_endpoint = oauth.token_endpoint.clone();
                        self.fhir.oauth_tls_ca_cert = oauth.tls_ca_cert.as_ref()
                            .map(|p| p.display().to_string()).unwrap_or_default();
                        self.fhir.client_id = oauth.client_id.clone();
                        self.fhir.client_secret = oauth.client_secret.clone();
                    } else {
                        self.fhir.oauth_enabled = false;
                        self.fhir.token_endpoint.clear();
                        self.fhir.oauth_tls_ca_cert.clear();
                        self.fhir.client_id.clear();
                        self.fhir.client_secret.clear();
                    }
                } else {
                    self.fhir = FhirEdit {
                        path: "/fhir".into(),
                        dicomweb_host: "localhost".into(),
                        ..Default::default()
                    };
                }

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
                self.dw_backend.auth_token = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.auth_token.clone())
                    .unwrap_or_default();
                self.dw_backend.parallel_retrieve_threshold = cfg
                    .dicomweb
                    .as_ref()
                    .and_then(|c| c.parallel_retrieve_threshold.map(|n| n.to_string()))
                    .unwrap_or_default();
                self.dw_backend.max_parallel_connections = cfg
                    .dicomweb
                    .as_ref()
                    .map(|c| c.max_parallel_connections.to_string())
                    .unwrap_or_else(|| "20".to_string());
                self.dw_backend.acquire_timeout_secs = cfg
                    .dicomweb
                    .as_ref()
                    .map(|c| c.acquire_timeout_secs.to_string())
                    .unwrap_or_else(|| "300".to_string());

                // Archive backend
                if let Some(arc) = &cfg.archive {
                    self.archive.dir = arc.dir.display().to_string();
                    self.archive.accept_any_aet = arc.accept_any_aet;
                    self.archive.allow_delete = arc.allow_delete;
                    self.archive.changes = arc.changes;
                    self.archive.changes_retain = arc.changes_retain.to_string();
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
                    self.dimse_client.acquire_timeout_secs = dc.acquire_timeout_secs.to_string();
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
                    self.dimse_client.auth_token = dc.auth_token.clone().unwrap_or_default();
                }

                // Move destinations
                self.move_destinations = cfg.move_destinations.iter().map(|m| MoveDestEdit {
                    ae_title: m.ae_title.clone(),
                    host: m.host.clone().unwrap_or_default(),
                    port: m.port.map(|p| p.to_string()).unwrap_or_default(),
                    tls_server_name: m.tls_server_name.clone().unwrap_or_default(),
                    tls_ca_cert: m.tls_ca_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    tls_client_cert: m.tls_client_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                    tls_client_key: m.tls_client_key.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
                }).collect();

                // Log
                self.log.level = LOG_LEVELS.iter().position(|&l| l == cfg.log.level.as_str()).unwrap_or(2);
                self.log.file = cfg.log.file;

                // Auth
                if let Some(auth_cfg) = &cfg.auth {
                    self.auth.enabled = true;
                    self.auth.secret_key = auth_cfg.secret_key.clone();
                    self.auth.clients = auth_cfg.clients.iter().map(|c| ClientAuthEdit {
                        ae_title: c.ae_title.clone(),
                        description: c.description.clone(),
                        token_hash: c.token_hash.clone(),
                    }).collect();
                } else {
                    self.auth = AuthEdit::default();
                }

                self.status = format!("Loaded {}", self.config_path.display());
                self.status_error = false;
                self.dimse_echo_status.clear();
                self.dimse_echo_details.clear();
                self.dicomweb_echo_status.clear();
                self.dicomweb_echo_details.clear();
                self.fhir_echo_status.clear();
                self.fhir_oauth_echo_status.clear();
            }
            Err(e) => {
                self.status = format!("Load error: {e}");
                self.status_error = true;
            }
        }
    }

    pub fn save(&mut self) {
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
                // Blank means "let the gateway derive it" — write no key at all,
                // so the file keeps tracking `max_associations` instead of
                // pinning whatever the derived value happened to be today.
                set_optional_int(st, "max_associations_per_peer", &self.scp.max_assoc_per_peer);
                if let Ok(p) = self.scp.idle_timeout_secs.trim().parse::<i64>() {
                    st["idle_timeout_secs"] = value(p);
                }
            }

            let has_dw = self.frontend.mode == 1 || self.frontend.mode == 2;
            if has_dw {
                let dw = t["dicomweb"].or_insert(Item::Table(Table::new()));
                let dt = dw.as_table_mut().unwrap();
                dt["bind_addr"] = value(self.frontend.bind_addr.trim());
                let dicomweb_path = {
                    let trimmed = self.frontend.path.trim();
                    if trimmed.is_empty() { "/dicomweb" } else { trimmed }
                };
                dt["path"] = value(dicomweb_path);
                if let Ok(n) = self.frontend.max_concurrent_requests.trim().parse::<i64>() {
                    dt["max_concurrent_requests"] = value(n);
                }
                set_optional_int(
                    dt,
                    "max_concurrent_requests_per_client",
                    &self.frontend.max_concurrent_requests_per_client,
                );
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
            set_optional_str(t, "tls_client_ca", &self.frontend.tls_client_ca);
            // Omit the client-auth keys at "off" so existing configs stay untouched.
            for (key, mode) in [
                ("tls_client_auth_dimse", self.frontend.tls_client_auth_dimse),
                ("tls_client_auth_dicomweb", self.frontend.tls_client_auth_dicomweb),
            ] {
                if mode == 0 {
                    t.remove(key);
                } else {
                    t[key] = value(FRONTEND_CLIENT_AUTH_MODES[mode.min(2)]);
                }
            }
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
                set_optional_str(t, "auth_token", &self.dw_backend.auth_token);
                if let Ok(n) = self.dw_backend.parallel_retrieve_threshold.trim().parse::<i64>() {
                    t["parallel_retrieve_threshold"] = value(n);
                    if let Ok(m) = self.dw_backend.max_parallel_connections.trim().parse::<i64>() {
                        t["max_parallel_connections"] = value(m);
                    } else {
                        t.remove("max_parallel_connections");
                    }
                    if let Ok(s) = self.dw_backend.acquire_timeout_secs.trim().parse::<i64>() {
                        t["acquire_timeout_secs"] = value(s);
                    } else {
                        t.remove("acquire_timeout_secs");
                    }
                } else {
                    t.remove("parallel_retrieve_threshold");
                    t.remove("max_parallel_connections");
                    t.remove("acquire_timeout_secs");
                }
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
                t["allow_delete"] = value(self.archive.allow_delete);
                t["changes"] = value(self.archive.changes);
                t["changes_retain"] =
                    value(self.archive.changes_retain.trim().parse::<i64>().unwrap_or(100_000));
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
                if let Ok(s) = self.dimse_client.acquire_timeout_secs.trim().parse::<i64>() {
                    t["acquire_timeout_secs"] = value(s);
                }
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
                set_optional_str(t, "auth_token", &self.dimse_client.auth_token);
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
            t["file"] = toml_edit::value(self.log.file);
        }

        // [auth] + [[auth.clients]]
        if self.auth.enabled {
            if self.auth.secret_key.trim().is_empty() {
                self.auth.secret_key = dicom_gateway::auth::generate_secret_key();
            }
            let auth = doc["auth"].or_insert(Item::Table(Table::new()));
            let t = auth.as_table_mut().unwrap();
            t["secret_key"] = value(self.auth.secret_key.trim());
            // Write clients as an array of inline tables
            if self.auth.clients.is_empty() {
                t.remove("clients");
            } else {
                let mut arr = Array::new();
                for c in &self.auth.clients {
                    let mut inner = toml_edit::InlineTable::new();
                    inner.insert("ae_title", c.ae_title.trim().into());
                    if !c.description.trim().is_empty() {
                        inner.insert("description", c.description.trim().into());
                    }
                    inner.insert("token_hash", c.token_hash.trim().into());
                    arr.push(toml_edit::Value::InlineTable(inner));
                }
                t["clients"] = Item::Value(toml_edit::Value::Array(arr));
            }
        } else {
            doc.remove("auth");
        }

        // [fhir] — only when archive backend
        if self.backend.mode == 0 && self.fhir.enabled {
            let fhir_table = doc["fhir"].or_insert(Item::Table(Table::new()));
            let t = fhir_table.as_table_mut().unwrap();
            t["mode"] = value(FHIR_MODES[self.fhir.mode]);
            match self.fhir.mode {
                0 => {
                    // local
                    let fhir_path = self.fhir.path.trim();
                    t["path"] = value(if fhir_path.is_empty() { "/fhir" } else { fhir_path });
                    let scheme = if self.frontend.tls_dicomweb_enabled { "https" } else { "http" };
                    let port = self.frontend.bind_addr.trim().rsplit(':').next().unwrap_or("8080");
                    let dw_path = { let p = self.frontend.path.trim(); if p.is_empty() { "/dicomweb" } else { p } };
                    let host = { let h = self.fhir.dicomweb_host.trim(); if h.is_empty() { "localhost" } else { h } };
                    t["dicomweb_endpoint_url"] = value(format!("{scheme}://{host}:{port}{dw_path}"));
                    t.remove("endpoint");
                    t.remove("oauth");
                }
                _ => {
                    // remote
                    t["endpoint"] = value(self.fhir.endpoint.trim());
                    t.remove("path");
                    t.remove("dicomweb_endpoint_url");
                    set_optional_str(t, "tls_ca_cert", &self.fhir.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.fhir.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.fhir.tls_client_key);
                    if self.fhir.oauth_enabled {
                        let oauth = t["oauth"].or_insert(Item::Table(Table::new()));
                        let ot = oauth.as_table_mut().unwrap();
                        ot["token_endpoint"] = value(self.fhir.token_endpoint.trim());
                        ot["client_id"] = value(self.fhir.client_id.trim());
                        ot["client_secret"] = value(self.fhir.client_secret.trim());
                        set_optional_str(ot, "tls_ca_cert", &self.fhir.oauth_tls_ca_cert);
                    } else {
                        t.remove("oauth");
                    }
                }
            }
        } else {
            doc.remove("fhir");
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

    pub(super) fn frontend_tls_prefix_and_host_hint(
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

    pub(super) fn run_dimse_echo(&mut self) {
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
                if self.dimse_client.use_tls && self.dimse_client.tls_ca_cert.trim().is_empty()
                    && let Ok(cert) = retrieve_dimse_server_cert(&self.dimse_client) {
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

    pub(super) fn run_dicomweb_echo(&mut self) {
        self.backend_cert_prompt = None;
        match dicomweb_echo_from_edit(&self.dw_backend) {
            Ok((endpoint, status, probe)) => {
                self.dicomweb_echo_status = "DICOMWeb echo succeeded".to_string();
                self.dicomweb_echo_details =
                    format!("{probe} succeeded: endpoint={endpoint}, status={status}");
                self.status = self.dicomweb_echo_status.clone();
                self.status_error = false;
            }
            Err(e) => {
                self.dicomweb_echo_status = "DICOMWeb echo failed".to_string();
                self.dicomweb_echo_details = e.to_string();
                self.status = format!("DICOMWeb echo failed: {e}");
                self.status_error = true;
                if self.dw_backend.use_tls && self.dw_backend.tls_ca_cert.trim().is_empty()
                    && let Ok(cert) = retrieve_dicomweb_server_cert(&self.dw_backend) {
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

    pub(super) fn run_fhir_echo(&mut self) {
        self.backend_cert_prompt = None;
        match fhir_echo_from_url(&self.fhir.endpoint, &self.fhir.tls_ca_cert) {
            Ok(()) => {
                self.fhir_echo_status = "OK".to_string();
                self.status = "FHIR connection test succeeded".to_string();
                self.status_error = false;
            }
            Err(e) => {
                self.fhir_echo_status = format!("Failed: {e}");
                self.status = format!("FHIR connection test failed: {e}");
                self.status_error = true;
                let endpoint = self.fhir.endpoint.trim().to_string();
                if self.fhir.tls_ca_cert.trim().is_empty()
                    && endpoint.starts_with("https")
                    && let Ok(cert) = retrieve_fhir_server_cert(&endpoint)
                {
                    self.backend_cert_prompt = Some(BackendCertPromptState {
                        target: BackendTlsTarget::FhirEndpoint,
                        title: "Untrusted FHIR TLS certificate".to_string(),
                        error: e,
                        cert,
                    });
                }
            }
        }
    }

    pub(super) fn run_fhir_oauth_echo(&mut self) {
        self.backend_cert_prompt = None;
        let oauth_ca = self.fhir.oauth_tls_ca_cert.clone();
        let effective_ca = if oauth_ca.trim().is_empty() { &self.fhir.tls_ca_cert } else { &oauth_ca };
        match fhir_oauth_echo_from_url(&self.fhir.token_endpoint, effective_ca) {
            Ok(()) => {
                self.fhir_oauth_echo_status = "OK".to_string();
                self.status = "FHIR OAuth connection test succeeded".to_string();
                self.status_error = false;
            }
            Err(e) => {
                self.fhir_oauth_echo_status = format!("Failed: {e}");
                self.status = format!("FHIR OAuth connection test failed: {e}");
                self.status_error = true;
                let token_endpoint = self.fhir.token_endpoint.trim().to_string();
                if self.fhir.oauth_tls_ca_cert.trim().is_empty()
                    && token_endpoint.starts_with("https")
                    && let Ok(cert) = retrieve_fhir_oauth_cert(&token_endpoint)
                {
                    self.backend_cert_prompt = Some(BackendCertPromptState {
                        target: BackendTlsTarget::FhirOAuth,
                        title: "Untrusted OAuth TLS certificate".to_string(),
                        error: e,
                        cert,
                    });
                }
            }
        }
    }

    pub(super) fn open_cert_dialog(&mut self, target: FrontendTlsTarget) {
        let (prefix, host_hint) = self.frontend_tls_prefix_and_host_hint(target);
        let mut details = CertDetailsEdit {
            common_name: prefix.to_string(),
            organization: "dicom-gateway".to_string(),
            san_dns_csv: "localhost".to_string(),
            san_ip_csv: "127.0.0.1,::1".to_string(),
            valid_from_ymd: "2026-01-01".to_string(),
            valid_to_ymd: "2036-01-01".to_string(),
            ..Default::default()
        };

        if let Some(host) = host_hint.map(|h| h.trim().to_string())
            && !host.is_empty() && host != "0.0.0.0" && host != "::" {
                if host.parse::<IpAddr>().is_ok() {
                    details.san_ip_csv = merge_csv_values(&details.san_ip_csv, &host);
                } else {
                    details.san_dns_csv = merge_csv_values(&details.san_dns_csv, &host);
                }
            }

        self.cert_dialog = Some(CertDialogState { target, details });
    }

    pub(super) fn generate_self_signed_frontend_tls(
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

    pub(super) fn frontend_tls_config_warnings(&self) -> Vec<String> {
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

        // Client-certificate authentication (mTLS) — mirror the gateway's
        // fail-closed startup rules so a config that will not start is
        // flagged at save time.
        let mut client_auth_active = false;
        for (label, mode, tls_enabled, active) in [
            ("DIMSE", self.frontend.tls_client_auth_dimse, self.frontend.tls_dimse_enabled, dimse_active),
            ("DICOMWeb", self.frontend.tls_client_auth_dicomweb, self.frontend.tls_dicomweb_enabled, dicomweb_active),
        ] {
            if !active || mode == 0 {
                continue;
            }
            client_auth_active = true;
            if !tls_enabled {
                warnings.push(format!(
                    "{label} client cert auth is set but TLS is disabled for that listener"
                ));
            } else if missing_material {
                warnings.push(format!(
                    "{label} client cert auth requires the TLS cert/key files"
                ));
            }
        }
        if client_auth_active {
            let ca = self.frontend.tls_client_ca.trim();
            if ca.is_empty() {
                warnings.push("client cert auth is set but no client CA file is configured".to_string());
            } else if let Some(w) = client_ca_file_warning(ca) {
                warnings.push(w);
            }
        }

        warnings
    }
}

/// Eagerly check that a client CA path is readable PEM with at least one
/// certificate, so misconfiguration surfaces at save time instead of at the
/// gateway's (fail-closed) startup.
fn client_ca_file_warning(path: &str) -> Option<String> {
    match std::fs::read(path) {
        Err(e) => Some(format!("client CA file {path} cannot be read: {e}")),
        Ok(pem) => {
            let certs: Result<Vec<_>, _> = rustls_pemfile::certs(&mut pem.as_slice()).collect();
            match certs {
                Err(_) => Some(format!("client CA file {path} is not valid certificate PEM")),
                Ok(v) if v.is_empty() => {
                    Some(format!("client CA file {path} contains no certificates"))
                }
                Ok(_) => None,
            }
        }
    }
}
