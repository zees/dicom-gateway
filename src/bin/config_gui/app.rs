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
use dicom_gateway::config::{self, FrontendClientAuthMode};
use super::models::*;
use super::utils::{
    extract_host_from_bind_addr, merge_csv_values,
};
use super::probe;
use dicom_gateway::config_edit::validate;
use dicom_gateway::pki::{self, CertDetails};
use dicom_gateway::probe::{
    cert::{retrieve_dicomweb, retrieve_dimse, retrieve_https, BackendTlsTarget},
    dicomweb_echo, dimse_echo, fhir_echo, fhir_oauth_echo,
};

impl ConfigApp {
    pub fn load(path: PathBuf) -> Self {
        let mut app = Self {
            config_path: path.clone(),
            startup_files: None,
            draft: ConfigDraft::new(),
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
            draft: ConfigDraft::new(),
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

    /// Re-read the file into the draft, discarding unsaved edits.
    pub fn reload(&mut self) {
        // Parsed, not validated: a file the gateway refuses to start with is
        // exactly the one that has to open here, or there is nowhere to fix
        // it. The refusal is shown instead of swallowed, and `save` is what
        // keeps it from being written back.
        match config::parse_file(&self.config_path) {
            Ok(cfg) => {
                // From a fresh draft, so a key removed from the file since the
                // last load reverts to its default rather than lingering.
                self.draft = ConfigDraft::new();
                self.draft.from_config(&cfg);
                match config::validate(&cfg) {
                    Ok(()) => {
                        self.status = format!("Loaded {}", self.config_path.display());
                        self.status_error = false;
                    }
                    Err(e) => {
                        self.status = format!(
                            "Loaded {} — but the gateway will not start with it: {e:#}",
                            self.config_path.display()
                        );
                        self.status_error = true;
                    }
                }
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

    /// Write the draft back, keeping the file's comments and layout.
    pub fn save(&mut self) {
        // The admin panel is collapsed by default, so its warnings have to
        // reach the operator on the way out too — otherwise a setting that
        // stops the UI coming up is only discovered after the restart.
        let mut warnings = self.frontend_tls_config_warnings();
        warnings.extend(validate::admin_warnings(
            &self.draft.admin,
            self.draft.admin.accounts,
        ));
        let path = self.config_path.clone();

        // Checked, not just written: a save here restarts a service around the
        // result, and a value the gateway refuses (an empty bind address, say)
        // would otherwise only announce itself as an instance that never came
        // back up.
        if let Err(e) = self.draft.check(&path) {
            self.status = format!("Not saved — {e:#}");
            self.status_error = true;
            return;
        }

        match self.draft.write(&path) {
            Ok(()) => {
                if warnings.is_empty() {
                    self.status = format!("Saved {}", path.display());
                    self.status_error = false;
                } else {
                    self.status = format!(
                        "Saved {} (Warning: {})",
                        path.display(),
                        warnings.join("; ")
                    );
                    self.status_error = true;
                }
            }
            Err(e) => {
                self.status = format!("Save error: {e:#}");
                self.status_error = true;
            }
        }
    }

    pub(super) fn frontend_tls_prefix_and_host_hint(
        &self,
        target: FrontendTlsTarget,
    ) -> (&'static str, Option<String>) {
        match target {
            FrontendTlsTarget::Dimse => ("dimse-frontend", Some(self.draft.scp.host.trim().to_string())),
            FrontendTlsTarget::DicomWeb => (
                "dicomweb-frontend",
                extract_host_from_bind_addr(self.draft.frontend.bind_addr.trim()),
            ),
        }
    }

    pub(super) fn run_dimse_echo(&mut self) {
        self.backend_cert_prompt = None;
        match dimse_echo(&probe::dimse_target(&self.draft.dimse_client)) {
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
                if self.draft.dimse_client.use_tls && self.draft.dimse_client.tls_ca_cert.trim().is_empty()
                    && let Ok(cert) = retrieve_dimse(&probe::dimse_target(&self.draft.dimse_client)) {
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
        match dicomweb_echo(&probe::dicomweb_target(&self.draft.dw_backend)) {
            Ok(outcome) => {
                self.dicomweb_echo_status = "DICOMWeb echo succeeded".to_string();
                self.dicomweb_echo_details = format!(
                    "{} succeeded: endpoint={}, status={}",
                    outcome.method, outcome.url, outcome.status
                );
                self.status = self.dicomweb_echo_status.clone();
                self.status_error = false;
            }
            Err(e) => {
                self.dicomweb_echo_status = "DICOMWeb echo failed".to_string();
                self.dicomweb_echo_details = e.to_string();
                self.status = format!("DICOMWeb echo failed: {e}");
                self.status_error = true;
                if self.draft.dw_backend.use_tls && self.draft.dw_backend.tls_ca_cert.trim().is_empty()
                    && let Ok(cert) = retrieve_dicomweb(&probe::dicomweb_target(&self.draft.dw_backend)) {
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
        match fhir_echo(&self.draft.fhir.endpoint, &self.draft.fhir.tls_ca_cert) {
            Ok(()) => {
                self.fhir_echo_status = "OK".to_string();
                self.status = "FHIR connection test succeeded".to_string();
                self.status_error = false;
            }
            Err(e) => {
                self.fhir_echo_status = format!("Failed: {e}");
                self.status = format!("FHIR connection test failed: {e}");
                self.status_error = true;
                let endpoint = self.draft.fhir.endpoint.trim().to_string();
                if self.draft.fhir.tls_ca_cert.trim().is_empty()
                    && endpoint.starts_with("https")
                    && let Ok(cert) = retrieve_https(&endpoint)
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
        let oauth_ca = self.draft.fhir.oauth_tls_ca_cert.clone();
        let effective_ca = if oauth_ca.trim().is_empty() { &self.draft.fhir.tls_ca_cert } else { &oauth_ca };
        match fhir_oauth_echo(&self.draft.fhir.token_endpoint, effective_ca) {
            Ok(()) => {
                self.fhir_oauth_echo_status = "OK".to_string();
                self.status = "FHIR OAuth connection test succeeded".to_string();
                self.status_error = false;
            }
            Err(e) => {
                self.fhir_oauth_echo_status = format!("Failed: {e}");
                self.status = format!("FHIR OAuth connection test failed: {e}");
                self.status_error = true;
                let token_endpoint = self.draft.fhir.token_endpoint.trim().to_string();
                if self.draft.fhir.oauth_tls_ca_cert.trim().is_empty()
                    && token_endpoint.starts_with("https")
                    && let Ok(cert) = retrieve_https(&token_endpoint)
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
        let mut details = CertDetails {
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
        details: &CertDetails,
    ) {
        let (prefix, _) = self.frontend_tls_prefix_and_host_hint(target);

        let base_dir = self
            .config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let cert_path = base_dir.join(format!("{prefix}-selfsigned-cert.pem"));
        let key_path = base_dir.join(format!("{prefix}-selfsigned-key.pem"));

        match pki::self_signed(details) {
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
                self.draft.frontend.tls_cert = cert_path.display().to_string();
                self.draft.frontend.tls_key = key_path.display().to_string();
                match target {
                    FrontendTlsTarget::Dimse => self.draft.frontend.tls_dimse_enabled = true,
                    FrontendTlsTarget::DicomWeb => self.draft.frontend.tls_dicomweb_enabled = true,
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

    /// Everything wrong with the frontend's TLS settings.
    ///
    /// The rules live in the library, so this editor and the browser one warn
    /// about the same configurations in the same words.
    pub(super) fn frontend_tls_config_warnings(&self) -> Vec<String> {
        validate::frontend_tls_warnings(&validate::FrontendTlsDraft {
            dimse_active: self.draft.frontend.mode == 0 || self.draft.frontend.mode == 2,
            dicomweb_active: self.draft.frontend.mode == 1 || self.draft.frontend.mode == 2,
            tls_dimse_enabled: self.draft.frontend.tls_dimse_enabled,
            tls_dicomweb_enabled: self.draft.frontend.tls_dicomweb_enabled,
            tls_cert: self.draft.frontend.tls_cert.clone(),
            tls_key: self.draft.frontend.tls_key.clone(),
            tls_client_ca: self.draft.frontend.tls_client_ca.clone(),
            client_auth_dimse: client_auth_mode(self.draft.frontend.tls_client_auth_dimse),
            client_auth_dicomweb: client_auth_mode(self.draft.frontend.tls_client_auth_dicomweb),
        })
    }
}

/// The dropdown index, as the mode the gateway understands.
fn client_auth_mode(index: usize) -> FrontendClientAuthMode {
    match index {
        1 => FrontendClientAuthMode::Optional,
        2 => FrontendClientAuthMode::Required,
        _ => FrontendClientAuthMode::Off,
    }
}
