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
//! The Frontend sub-tabs of the configuration form: what this gateway accepts.

use super::*;

pub(super) fn frontend_mode(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.mode",
        group: Group::Frontend,
        title: "Mode",
        reason: "",
        when: &[],
        note: "What this gateway accepts.",
        fields: vec![
            select("frontend.mode", "Mode", FRONTEND_MODES, d.frontend.mode,
                "\"both\" requires the archive backend"),
        ],
        subsection: None,
    }
}

pub(super) fn apply_frontend_mode(d: &mut ConfigDraft, f: &Submitted) {
    f.index("frontend.mode", FRONTEND_MODES, &mut d.frontend.mode);
}

pub(super) fn frontend_dimse(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.dimse",
        group: Group::Frontend,
        title: "DIMSE Frontend",
        reason: "Only when the Frontend Mode is “dimse” or “both”",
        when: DIMSE_FRONTEND,
        note: "",
        fields: vec![
            text("scp.ae_title", "AE title", &d.scp.ae_title, ""),
            text("scp.host", "Host", &d.scp.host, "0.0.0.0 listens on every interface"),
            number("scp.port", "Port", &d.scp.port, ""),
            number("scp.max_pdu", "Max PDU length", &d.scp.max_pdu, "bytes"),
            number("scp.max_assoc", "Max associations", &d.scp.max_assoc, ""),
            number("scp.max_assoc_per_peer", "Max per peer", &d.scp.max_assoc_per_peer,
                "blank shares the pool between peers; 0 disables the cap"),
            number("scp.idle_timeout_secs", "Idle timeout", &d.scp.idle_timeout_secs, "seconds"),
            boolean("scp.shutdown_wait_limit", "Limit the shutdown wait", d.scp.shutdown_wait_limit,
                "on a stop or restart, close associations still open after the limit; off waits as long as they last"),
            number("scp.shutdown_wait_limit_secs", "Shutdown wait limit", &d.scp.shutdown_wait_limit_secs, "seconds"),
            list("scp.extra_sop_classes", "Extra SOP classes", &d.scp.extra_sop_classes,
                "one UID per line — private storage classes to accept besides the built-in set"),
            boolean("scp.accept_unknown_sop_classes", "Accept unknown SOP classes",
                d.scp.accept_unknown_sop_classes,
                "accept every proposed abstract syntax; unsupported services are refused per request"),
            number("scp.cmove_associations", "C-MOVE associations", &d.scp.cmove_associations,
                "parallel C-STORE associations per C-MOVE; a destination may override it"),
        ],
        subsection: Some(Subsection {
            title: "Services",
            note: "Unticked services are not accepted at association negotiation, and are \
                   answered 0122H (SOP Class not supported) if requested anyway.",
            fields: service_fields(&SCP_SERVICE_FIELDS, &DimseService::ALL,
                DimseService::id, DimseService::label, &d.scp.services),
        }),
    }
}

pub(super) fn apply_frontend_dimse(d: &mut ConfigDraft, f: &Submitted) {
    f.text("scp.ae_title", &mut d.scp.ae_title);
    f.text("scp.host", &mut d.scp.host);
    f.text("scp.port", &mut d.scp.port);
    f.text("scp.max_pdu", &mut d.scp.max_pdu);
    f.text("scp.max_assoc", &mut d.scp.max_assoc);
    f.text("scp.max_assoc_per_peer", &mut d.scp.max_assoc_per_peer);
    f.text("scp.idle_timeout_secs", &mut d.scp.idle_timeout_secs);
    d.scp.shutdown_wait_limit = f.checked("scp.shutdown_wait_limit");
    f.text("scp.shutdown_wait_limit_secs", &mut d.scp.shutdown_wait_limit_secs);
    f.text("scp.extra_sop_classes", &mut d.scp.extra_sop_classes);
    d.scp.accept_unknown_sop_classes = f.checked("scp.accept_unknown_sop_classes");
    f.text("scp.cmove_associations", &mut d.scp.cmove_associations);
    apply_services(&mut d.scp.services, &SCP_SERVICE_FIELDS, &DimseService::ALL, DimseService::id, f);
    apply_move_destinations(d, f.0);
}

pub(super) fn pipelines() -> Section {
    Section {
        key: PIPELINES_KEY,
        group: Group::Frontend,
        title: "Pipelines",
        reason: "Only when the Frontend Mode is “dimse” or “both”",
        when: DIMSE_FRONTEND,
        note: "Extra AE titles whose instances run through a script on their way to the backend (alpha). Associations to any other AE title are not affected.",
        fields: Vec::new(),
        subsection: None,
    }
}

pub(super) fn frontend_dicomweb(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.dicomweb",
        group: Group::Frontend,
        title: "DICOMWeb Frontend",
        reason: "Only when the Frontend Mode is “dicom_web” or “both”",
        when: DICOMWEB_FRONTEND,
        note: "",
        fields: vec![
            text("frontend.bind_addr", "Bind address", &d.frontend.bind_addr, ""),
            text("frontend.path", "Mount path", &d.frontend.path, ""),
            number("frontend.max_concurrent_requests", "Max concurrent requests",
                &d.frontend.max_concurrent_requests, "0 disables the cap"),
            number("frontend.max_concurrent_requests_per_client", "Max per client",
                &d.frontend.max_concurrent_requests_per_client,
                "blank shares the cap between clients; 0 disables it"),
            text("frontend.public_url", "Public URL", &d.frontend.public_url,
                "the URL clients reach this service at, mount path included — needed behind a \
                 reverse proxy for WADO-RS metadata; blank uses the request's Host"),
            list("frontend.cors_allowed_origins", "CORS origins", &d.frontend.cors_allowed_origins,
                "one origin per line, e.g. http://localhost:3000 for a browser viewer; blank sends no CORS headers"),
            select("frontend.encoding", "Encoding", FRONTEND_ENCODINGS, d.frontend.encoding,
                "what the frontend serves and accepts: binary is Part-10 (WADO-RS instances, STOW-RS of \
                 application/dicom); json is DICOM JSON (metadata, bulk data, frames, JSON STOW-RS). \
                 QIDO-RS is JSON either way"),
        ],
        subsection: Some(Subsection {
            title: "Services",
            note: "Unticked services have no routes: they answer 404, or 405 where another \
                   method shares the path, and are left out of OPTIONS and the capabilities document.",
            fields: service_fields(&DICOMWEB_FRONTEND_SERVICE_FIELDS,
                &DicomWebService::FRONTEND, DicomWebService::id, DicomWebService::label,
                &d.frontend.services),
        }),
    }
}

pub(super) fn apply_frontend_dicomweb(d: &mut ConfigDraft, f: &Submitted) {
    f.text("frontend.bind_addr", &mut d.frontend.bind_addr);
    f.text("frontend.path", &mut d.frontend.path);
    f.text("frontend.max_concurrent_requests", &mut d.frontend.max_concurrent_requests);
    f.text("frontend.max_concurrent_requests_per_client", &mut d.frontend.max_concurrent_requests_per_client);
    f.text("frontend.public_url", &mut d.frontend.public_url);
    f.text("frontend.cors_allowed_origins", &mut d.frontend.cors_allowed_origins);
    f.index("frontend.encoding", FRONTEND_ENCODINGS, &mut d.frontend.encoding);
    apply_services(&mut d.frontend.services, &DICOMWEB_FRONTEND_SERVICE_FIELDS,
        &DicomWebService::FRONTEND, DicomWebService::id, f);
}

pub(super) fn fhir(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.fhir",
        group: Group::Frontend,
        title: "FHIR",
        reason: "Only when the Backend Mode is “archive”",
        when: ARCHIVE_BACKEND,
        note: "Requires the Archive Backend.",
        fields: vec![
            boolean("fhir.enabled", "Enabled", d.fhir.enabled, ""),
            select("fhir.mode", "Mode", FHIR_MODES, d.fhir.mode, "").when(FHIR_ON),
            text("fhir.path", "Mount path", &d.fhir.path, "").when(FHIR_LOCAL),
            text("fhir.dicomweb_host", "DICOMWeb host", &d.fhir.dicomweb_host,
                "host embedded in ImagingStudy.endpoint").when(FHIR_LOCAL),
            text("fhir.endpoint", "Remote endpoint", &d.fhir.endpoint, "").when(FHIR_REMOTE),
            path("fhir.tls_ca_cert", "CA certificate", &d.fhir.tls_ca_cert, "").when(FHIR_REMOTE),
            path("fhir.tls_client_cert", "Client certificate", &d.fhir.tls_client_cert, "").when(FHIR_REMOTE),
            path("fhir.tls_client_key", "Client key", &d.fhir.tls_client_key, "").when(FHIR_REMOTE),
            boolean("fhir.oauth_enabled", "OAuth 2.0", d.fhir.oauth_enabled, "").when(FHIR_REMOTE),
            text("fhir.token_endpoint", "Token endpoint", &d.fhir.token_endpoint, "").when(FHIR_OAUTH),
            path("fhir.oauth_tls_ca_cert", "OAuth CA certificate", &d.fhir.oauth_tls_ca_cert, "").when(FHIR_OAUTH),
            text("fhir.client_id", "Client ID", &d.fhir.client_id, "").when(FHIR_OAUTH),
            secret("fhir.client_secret", "Client secret", &d.fhir.client_secret, "").when(FHIR_OAUTH),
        ],
        subsection: None,
    }
}

pub(super) fn apply_fhir(d: &mut ConfigDraft, f: &Submitted) {
    f.text("fhir.path", &mut d.fhir.path);
    f.text("fhir.dicomweb_host", &mut d.fhir.dicomweb_host);
    f.text("fhir.endpoint", &mut d.fhir.endpoint);
    f.text("fhir.tls_ca_cert", &mut d.fhir.tls_ca_cert);
    f.text("fhir.tls_client_cert", &mut d.fhir.tls_client_cert);
    f.text("fhir.tls_client_key", &mut d.fhir.tls_client_key);
    f.text("fhir.token_endpoint", &mut d.fhir.token_endpoint);
    f.text("fhir.oauth_tls_ca_cert", &mut d.fhir.oauth_tls_ca_cert);
    f.text("fhir.client_id", &mut d.fhir.client_id);
    f.text("fhir.client_secret", &mut d.fhir.client_secret);
    f.index("fhir.mode", FHIR_MODES, &mut d.fhir.mode);
    d.fhir.enabled = f.checked("fhir.enabled");
    d.fhir.oauth_enabled = f.checked("fhir.oauth_enabled");
}

pub(super) fn frontend_auth(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.auth",
        group: Group::Frontend,
        title: "Authentication",
        reason: "",
        when: &[],
        note: "JWT clients for the DICOMWeb Frontend — not the accounts that sign in here.",
        fields: vec![
            boolean("auth.enabled", "Enabled", d.auth.enabled, ""),
            select("auth.mode", "Mode", AUTH_MODES, d.auth.mode, "").when(AUTH_ON),
            secret("auth.secret_key", "Signing key", &d.auth.secret_key,
                "32 bytes of hex; generated on save when blank").when(AUTH_ON),
            boolean("auth.bind_identity", "Bind tokens to their client", d.auth.bind_identity,
                "a DIMSE caller's AE title, and a client certificate's common name, must equal the AE title the token was issued for").when(AUTH_ON),
        ],
        subsection: None,
    }
}

pub(super) fn apply_frontend_auth(d: &mut ConfigDraft, f: &Submitted) {
    f.text("auth.secret_key", &mut d.auth.secret_key);
    f.index("auth.mode", AUTH_MODES, &mut d.auth.mode);
    d.auth.enabled = f.checked("auth.enabled");
    // Only on the form while authentication is on; a form without it (auth
    // off) must not flip the stored value.
    if f.checked("auth.enabled") {
        d.auth.bind_identity = f.checked("auth.bind_identity");
    }
}

pub(super) fn frontend_tls(d: &ConfigDraft) -> Section {
    Section {
        key: "frontend.tls",
        group: Group::Frontend,
        title: "TLS",
        reason: "",
        when: &[],
        note: "Shared by both listeners.",
        fields: vec![
            path("frontend.tls_cert", "Certificate", &d.frontend.tls_cert, ""),
            path("frontend.tls_key", "Private key", &d.frontend.tls_key, ""),
            select("frontend.tls_version_mode", "Protocol versions",
                FRONTEND_TLS_VERSION_MODE_LABELS, d.frontend.tls_version_mode, ""),
            boolean("frontend.tls_dimse_enabled", "TLS for DIMSE", d.frontend.tls_dimse_enabled, ""),
            boolean("frontend.tls_dicomweb_enabled", "TLS for DICOMWeb", d.frontend.tls_dicomweb_enabled, ""),
            path("frontend.tls_client_ca", "Client CA bundle", &d.frontend.tls_client_ca,
                "required when either client-certificate mode is not \"off\""),
            path("frontend.tls_crl", "Revocation list (CRL)", &d.frontend.tls_crl,
                "written by the Clients page; a client certificate listed here is refused"),
            select("frontend.tls_client_auth_dimse", "Client certs (DIMSE)",
                FRONTEND_CLIENT_AUTH_MODES, d.frontend.tls_client_auth_dimse, ""),
            select("frontend.tls_client_auth_dicomweb", "Client certs (DICOMWeb)",
                FRONTEND_CLIENT_AUTH_MODES, d.frontend.tls_client_auth_dicomweb, ""),
        ],
        subsection: None,
    }
}

pub(super) fn apply_frontend_tls(d: &mut ConfigDraft, f: &Submitted) {
    f.text("frontend.tls_cert", &mut d.frontend.tls_cert);
    f.text("frontend.tls_key", &mut d.frontend.tls_key);
    f.text("frontend.tls_client_ca", &mut d.frontend.tls_client_ca);
    f.text("frontend.tls_crl", &mut d.frontend.tls_crl);
    f.index("frontend.tls_version_mode", FRONTEND_TLS_VERSION_MODE_LABELS, &mut d.frontend.tls_version_mode);
    f.index("frontend.tls_client_auth_dimse", FRONTEND_CLIENT_AUTH_MODES, &mut d.frontend.tls_client_auth_dimse);
    f.index("frontend.tls_client_auth_dicomweb", FRONTEND_CLIENT_AUTH_MODES, &mut d.frontend.tls_client_auth_dicomweb);
    d.frontend.tls_dimse_enabled = f.checked("frontend.tls_dimse_enabled");
    d.frontend.tls_dicomweb_enabled = f.checked("frontend.tls_dicomweb_enabled");
}

/// Rebuild the pipelines from the submitted rows.
pub(super) fn apply_pipelines(d: &mut ConfigDraft, form: &HashMap<String, String>) {
    use crate::pipeline::params::{from_form, ParamKind};

    let Some(rows) = submitted_rows(form, PIPELINE_PREFIX, ["ae_title", "script", "files"]) else {
        return;
    };
    d.pipelines = rows
        .into_iter()
        .enumerate()
        .map(|(row, [ae_title, script, files])| {
            let at = |field: &str| format!("{PIPELINE_PREFIX}.{row}.{field}");
            let params = if form.contains_key(&at("declared")) {
                let mut table = toml::Table::new();
                let typed = at("param.");
                for (key, text) in form {
                    let Some((kind, name)) = key.strip_prefix(&typed).and_then(|rest| rest.split_once('.')) else {
                        continue;
                    };
                    if let Some(kind) = ParamKind::parse(kind)
                        && let Some(value) = from_form(kind, text)
                    {
                        table.insert(name.to_string(), value);
                    }
                }
                let unticked = at("bool.");
                for key in form.keys() {
                    if let Some(name) = key.strip_prefix(&unticked)
                        && !table.contains_key(name)
                    {
                        table.insert(name.to_string(), toml::Value::Boolean(false));
                    }
                }
                toml::to_string(&table).unwrap_or_default()
            } else {
                form.get(&at("params")).cloned().unwrap_or_default()
            };
            PipelineEdit { ae_title, script, files, params }
        })
        .collect();
}

/// Rebuild the C-MOVE destination list from the submitted rows.
pub(super) fn apply_move_destinations(d: &mut ConfigDraft, form: &HashMap<String, String>) {
    let Some(rows) = submitted_rows(
        form,
        MOVE_DEST_PREFIX,
        [
            "ae_title",
            "host",
            "port",
            "tls_server_name",
            "tls_ca_cert",
            "tls_client_cert",
            "tls_client_key",
            "max_associations",
            "send_rs_url",
        ],
    ) else {
        return;
    };
    d.move_destinations = rows
        .into_iter()
        .map(
            |[ae_title, host, port, tls_server_name, tls_ca_cert, tls_client_cert, tls_client_key, max_associations, send_rs_url]| {
                MoveDestEdit {
                    ae_title,
                    host,
                    port,
                    tls_server_name,
                    tls_ca_cert,
                    tls_client_cert,
                    tls_client_key,
                    max_associations,
                    send_rs_url,
                }
            },
        )
        .collect();
}
