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
//! Filling a [`ConfigDraft`] from a loaded configuration, one section at a time.

use super::*;

impl ConfigDraft {
    /// `[frontend.scp]` and its pipelines.
    pub(super) fn read_scp(&mut self, cfg: &Config) {
        self.scp.ae_title = cfg.frontend.scp.ae_title.clone();
        self.scp.host = cfg.frontend.scp.host.clone();
        self.scp.port = cfg.frontend.scp.port.to_string();
        self.scp.max_pdu = cfg.frontend.scp.max_pdu_length.to_string();
        self.scp.max_assoc = cfg.frontend.scp.max_associations.to_string();
        self.scp.max_assoc_per_peer = cfg.frontend.scp.max_associations_per_peer
            .map(|n| n.to_string()).unwrap_or_default();
        self.scp.idle_timeout_secs = cfg.frontend.scp.idle_timeout_secs.to_string();
        self.scp.shutdown_wait_limit = cfg.frontend.scp.shutdown_wait_limit;
        self.scp.shutdown_wait_limit_secs = cfg.frontend.scp.shutdown_wait_limit_secs.to_string();
        self.scp.extra_sop_classes = cfg.frontend.scp.extra_sop_classes.join("\n");
        self.scp.accept_unknown_sop_classes = cfg.frontend.scp.accept_unknown_sop_classes;
        self.scp.cmove_associations = cfg.frontend.scp.cmove_associations.to_string();
        self.scp.services = ServiceSwitches::of(&cfg.frontend.scp.disabled_services, DimseService::id);
        self.pipelines = cfg.frontend.scp.pipelines.iter().map(|p| PipelineEdit {
            ae_title: p.ae_title.clone(),
            script: p.script.display().to_string(),
            files: p.files.as_ref().map(|f| f.display().to_string()).unwrap_or_default(),
            params: toml::to_string(&p.params).unwrap_or_default(),
        }).collect();
    }

    /// `[frontend]` and `[frontend.dicomweb]`.
    pub(super) fn read_frontend(&mut self, cfg: &Config) {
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
        self.frontend.services = cfg.frontend.dicomweb.as_ref()
            .map(|c| ServiceSwitches::of(&c.disabled_services, DicomWebService::id))
            .unwrap_or_default();
        self.frontend.public_url = cfg.frontend.dicomweb
            .as_ref().and_then(|c| c.public_url.clone()).unwrap_or_default();
        self.frontend.cors_allowed_origins = cfg.frontend.dicomweb
            .as_ref().map(|c| c.cors_allowed_origins.join("\n")).unwrap_or_default();
        self.frontend.encoding = cfg.frontend.dicomweb.as_ref()
            .and_then(|c| FrontendEncoding::ALL.iter().position(|e| *e == c.encoding))
            .unwrap_or(0);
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
        self.frontend.tls_crl = cfg.frontend.tls_crl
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
    }

    /// `[fhir]`, or the defaults when there is none.
    pub(super) fn read_fhir(&mut self, cfg: &Config) {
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
    }

    /// `[dicomweb]`, the DICOMweb backend.
    pub(super) fn read_dicomweb_backend(&mut self, cfg: &Config) {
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
        self.dw_backend.encoding = cfg.dicomweb.as_ref()
            .and_then(|c| BackendEncoding::ALL.iter().position(|e| *e == c.encoding))
            .unwrap_or(0);
        self.dw_backend.cache = cfg.dicomweb.as_ref()
            .map(|c| RetrieveCacheEdit::of(&c.cache))
            .unwrap_or_default();
        self.dw_backend.services = cfg.dicomweb.as_ref()
            .map(|c| ServiceSwitches::of(&c.disabled_services, DicomWebService::id))
            .unwrap_or_default();
    }

    /// `[archive]`.
    pub(super) fn read_archive(&mut self, cfg: &Config) {
        if let Some(arc) = &cfg.archive {
            self.archive.dir = arc.dir.display().to_string();
            self.archive.accept_any_aet = arc.accept_any_aet;
            self.archive.allow_delete = arc.allow_delete;
            self.archive.allow_patient_edit = arc.allow_patient_edit;
            self.archive.changes = arc.changes;
            self.archive.changes_retain = arc.changes_retain.to_string();
            self.archive.browser = arc.browser;
            self.archive.browser_bind_addr = arc.browser_bind_addr.clone();
            self.archive.allowed_callers = arc.allowed_callers.iter().map(|c| AllowedCallerEdit {
                ip: c.ip.clone().unwrap_or_default(),
                aet: c.aet.clone().unwrap_or_default(),
            }).collect();
        }
    }

    /// `[dimse_client]`, the DIMSE backend.
    pub(super) fn read_dimse_client(&mut self, cfg: &Config) {
        if let Some(dc) = &cfg.dimse_client {
            self.dimse_client.host = dc.host.clone();
            self.dimse_client.port = dc.port.to_string();
            self.dimse_client.calling_aet = dc.calling_ae_title.clone();
            self.dimse_client.called_aet = dc.called_ae_title.clone();
            self.dimse_client.max_connections = dc.max_connections.to_string();
            self.dimse_client.acquire_timeout_secs = dc.acquire_timeout_secs.to_string();
            self.dimse_client.max_pdu = dc.max_pdu_length.to_string();
            self.dimse_client.parallel_retrieve_threshold =
                dc.parallel_retrieve_threshold.to_string();
            self.dimse_client.retrieve_associations = dc.retrieve_associations.to_string();
            self.dimse_client.idle_association_secs = dc.idle_association_secs.to_string();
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
            self.dimse_client.extra_sop_classes = dc.extra_sop_classes.join("\n");
            self.dimse_client.cache = RetrieveCacheEdit::of(&dc.cache);
            self.dimse_client.services = ServiceSwitches::of(&dc.disabled_services, DimseService::id);
        }
    }

    /// `[[move_destinations]]`.
    pub(super) fn read_move_destinations(&mut self, cfg: &Config) {
        self.move_destinations = cfg.move_destinations.iter().map(|m| MoveDestEdit {
            ae_title: m.ae_title.clone(),
            host: m.host.clone().unwrap_or_default(),
            port: m.port.map(|p| p.to_string()).unwrap_or_default(),
            tls_server_name: m.tls_server_name.clone().unwrap_or_default(),
            tls_ca_cert: m.tls_ca_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            tls_client_cert: m.tls_client_cert.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            tls_client_key: m.tls_client_key.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            max_associations: m.max_associations.map(|n| n.to_string()).unwrap_or_default(),
            send_rs_url: m.send_rs_url.clone().unwrap_or_default(),
        }).collect();
    }

    /// `[admin]`.
    pub(super) fn read_admin(&mut self, cfg: &Config) {
        self.admin.enabled = cfg.admin.enabled;
        self.admin.bind_addr = cfg.admin.bind_addr.clone();
        self.admin.tls_cert = cfg.admin.tls_cert
            .as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.admin.tls_key = cfg.admin.tls_key
            .as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.admin.tls_client_ca = cfg.admin.tls_client_ca
            .as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.admin.require_client_cert = cfg.admin.require_client_cert;
        self.admin.accounts = cfg.admin.users
            .iter().filter(|u| !u.password_hash.trim().is_empty()).count();
        self.admin.allow_network_without_login = cfg.admin.allow_network_without_login;
        self.admin.allow_network_without_tls = cfg.admin.allow_network_without_tls;
    }

    /// `[atna]` with its repository and sender.
    pub(super) fn read_atna(&mut self, cfg: &Config) {
        let path_text = |p: &Option<std::path::PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        self.atna.enforce = cfg.atna.enforce;
        self.atna.audit_source_id = cfg.atna.audit_source_id.clone().unwrap_or_default();
        self.atna.enterprise_site_id = cfg.atna.enterprise_site_id.clone().unwrap_or_default();
        if let Some(repo) = &cfg.atna.repository {
            self.atna.repository = repo.enabled;
            self.atna.repository_db = path_text(&repo.db);
            self.atna.retain_days = repo.retain_days.to_string();
            self.atna.listen_tls = repo.listen_tls.clone().unwrap_or_default();
            self.atna.listen_udp = repo.listen_udp.clone().unwrap_or_default();
            self.atna.allowed_networks = repo.allowed_networks.join(", ");
        }
        if let Some(sender) = &cfg.atna.audit {
            self.atna.sender = sender.enabled;
            self.atna.host = sender.host.clone();
            self.atna.port = sender.port.map(|p| p.to_string()).unwrap_or_default();
            self.atna.transport = AUDIT_TRANSPORTS.iter().position(|t| *t == sender.transport.as_str()).unwrap_or(0);
            self.atna.tls_ca_cert = path_text(&sender.tls_ca_cert);
            self.atna.tls_client_cert = path_text(&sender.tls_client_cert);
            self.atna.tls_client_key = path_text(&sender.tls_client_key);
            self.atna.spool_max_bytes = sender.spool_max_bytes.to_string();
        }
    }

    /// `[auth]` and its clients.
    pub(super) fn read_auth(&mut self, cfg: &Config) {
        if let Some(auth_cfg) = &cfg.auth {
            self.auth.enabled = true;
            self.auth.secret_key = auth_cfg.secret_key.clone();
            self.auth.bind_identity = auth_cfg.bind_identity;
            self.auth.clients = auth_cfg.clients.iter().map(|c| ClientAuthEdit {
                ae_title: c.ae_title.clone(),
                description: c.description.clone(),
                token_hash: c.token_hash.clone(),
                cert_serial: c.cert_serial.clone().unwrap_or_default(),
                cert_fingerprint: c.cert_fingerprint.clone().unwrap_or_default(),
                cert_not_after: c.cert_not_after.clone().unwrap_or_default(),
                created: c.created.clone().unwrap_or_default(),
            }).collect();
        } else {
            self.auth = AuthEdit::default();
        }
    }
}
