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
//! The configuration form: a description of the fields, and the two directions
//! between that description and a [`ConfigDraft`].
//!
//! Both directions live in this one file on purpose. A field named in `fields()`
//! but missing from `apply()` would render as an input that silently discards
//! what the operator typed, and the two lists only stay in step by sitting next
//! to each other.
//!
//! The draft itself is the library's, shared with the tray's certificate
//! dialog — this module is only the web presentation of it.

use std::collections::HashMap;

use crate::config::{DicomWebService, DimseService, PERF_OPERATIONS};
use dicom_gateway::config_edit::draft::{
    AllowedCallerEdit, ConfigDraft, MoveDestEdit, PipelineEdit, RetrieveCacheEdit, ServiceSwitches, AUDIT_TRANSPORTS, AUTH_MODES, BACKEND_ENCODINGS, BACKEND_MODES, FHIR_MODES,
    FRONTEND_CLIENT_AUTH_MODES, FRONTEND_ENCODINGS, FRONTEND_MODES, FRONTEND_TLS_VERSION_MODE_LABELS, LOG_LEVELS,
    RETRIEVE_METHODS,
};

/// One condition on another control's value.
///
/// A rule is a slice of these, and every clause has to hold. Deliberately tiny:
/// the same rules are evaluated twice — here, to decide what the page arrives
/// with, and in the browser, to keep up as the operator changes a mode — and
/// anything more expressive would be two evaluators to keep in step.
#[derive(Clone, Copy)]
pub enum Clause {
    /// The named select currently holds one of these indices.
    SelectIn(&'static str, &'static [usize]),
    /// The named checkbox is ticked.
    Checked(&'static str),
}

/// When a section or field is relevant. Empty means always.
pub type When = &'static [Clause];

/// Encode a rule for the browser: `select:name=0,2;checked:name`.
pub fn encode(when: When) -> String {
    when.iter()
        .map(|clause| match clause {
            Clause::SelectIn(name, values) => format!(
                "select:{name}={}",
                values.iter().map(usize::to_string).collect::<Vec<_>>().join(",")
            ),
            Clause::Checked(name) => format!("checked:{name}"),
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// Whether a rule holds for the values currently in the draft.
pub fn holds(when: When, values: &HashMap<String, String>) -> bool {
    when.iter().all(|clause| match clause {
        Clause::SelectIn(name, wanted) => values
            .get(*name)
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|index| wanted.contains(&index)),
        Clause::Checked(name) => values.get(*name).map(String::as_str) == Some("true"),
    })
}

/// Every field's current value, keyed by name — what [`holds`] reads.
pub fn values(d: &ConfigDraft) -> HashMap<String, String> {
    sections(d)
        .into_iter()
        .flat_map(|section| section.all_fields())
        .map(|field| (field.name.to_string(), field.value))
        .collect()
}

/// How one field is presented and parsed.
pub enum Kind {
    Text,
    /// Multi-line text, one entry per line.
    List,
    /// Text plus a "browse" affordance rooted at the instance's own directories.
    Path,
    Number,
    Secret,
    Bool,
    /// Index into the given labels.
    Select(&'static [&'static str]),
}

pub struct Field {
    pub name: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub value: String,
    /// Shown under the input; empty for none.
    pub hint: &'static str,
    /// When this field applies.
    pub when: When,
}

impl Field {
    /// Show this field only while `when` holds.
    fn when(mut self, when: When) -> Self {
        self.when = when;
        self
    }
}

/// The top-level tab a section lives under.
///
/// Two levels, because eleven flat tabs asked an operator to hold the whole
/// configuration in their head to find one field. The split follows the two
/// halves a gateway actually has — what it accepts and where it sends — with
/// logging left over as its own thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Frontend,
    Backend,
    Logging,
    General,
}

impl Group {
    /// In tab-bar order.
    pub const ALL: [Group; 4] = [Group::Frontend, Group::Backend, Group::Logging, Group::General];

    pub fn title(self) -> &'static str {
        match self {
            Group::Frontend => "Frontend",
            Group::Backend => "Backend",
            Group::Logging => "Logging",
            Group::General => "General",
        }
    }

    /// Stable identifier, used in markup and round-tripped through the form.
    pub fn key(self) -> &'static str {
        match self {
            Group::Frontend => "frontend",
            Group::Backend => "backend",
            Group::Logging => "logging",
            Group::General => "general",
        }
    }
}

pub struct Section {
    /// Stable identifier for markup and the round-tripped `tab` field.
    ///
    /// Separate from [`Self::title`] because titles are no longer unique — both
    /// Frontend and Backend have a sub-tab called "Mode" — and because a
    /// renamed tab must not silently stop matching the probe it dispatches.
    pub key: &'static str,
    pub group: Group,
    /// Label on the sub-tab, read inside its group rather than on its own.
    pub title: &'static str,
    /// Shown under the heading; empty for none.
    pub note: &'static str,
    /// When this section applies.
    pub when: When,
    /// Why its tab is greyed out when it does not — shown as the tooltip.
    ///
    /// Written out rather than derived from [`When`], because "the backend mode
    /// is archive" is a sentence about this gateway and the clause is a pair of
    /// indices. A section with no rule needs no reason.
    pub reason: &'static str,
    pub fields: Vec<Field>,
    /// A group of fields shown under a heading of its own below the others:
    /// an interface's service switches, or the Archive's browser.
    pub subsection: Option<Subsection>,
}

impl Section {
    /// Its own fields, then its service switches.
    pub fn all_fields(self) -> impl Iterator<Item = Field> {
        self.fields.into_iter().chain(self.subsection.into_iter().flat_map(|s| s.fields))
    }
}

/// Fields under a heading of their own inside a sub-tab.
pub struct Subsection {
    pub title: &'static str,
    pub note: &'static str,
    pub fields: Vec<Field>,
}

fn text(name: &'static str, label: &'static str, value: &str, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::Text, value: value.to_string(), hint, when: &[] }
}

fn list(name: &'static str, label: &'static str, value: &str, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::List, value: value.to_string(), hint, when: &[] }
}

fn path(name: &'static str, label: &'static str, value: &str, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::Path, value: value.to_string(), hint, when: &[] }
}

fn number(name: &'static str, label: &'static str, value: &str, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::Number, value: value.to_string(), hint, when: &[] }
}

fn secret(name: &'static str, label: &'static str, value: &str, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::Secret, value: value.to_string(), hint, when: &[] }
}

/// The four `retrieve_cache*` fields: the switch shown under `on`, the limits
/// under `limits` (which includes the switch being ticked).
fn retrieve_cache_fields(
    [switch, max_bytes, idle, max_age]: [&'static str; 4],
    cache: &RetrieveCacheEdit,
    on: When,
    limits: When,
) -> [Field; 4] {
    [
        boolean(switch, "Retrieve cache", cache.retrieve_cache,
            "keep what WADO-RS metadata retrieved for the frame requests that follow; needed for metadata, bulk data and frames")
            .when(on),
        number(max_bytes, "Cache size", &cache.retrieve_cache_max_bytes,
            "bytes; least recently used evicted beyond it")
            .when(limits),
        number(idle, "Cache idle expiry", &cache.retrieve_cache_idle_secs, "seconds after last use")
            .when(limits),
        number(max_age, "Cache max age", &cache.retrieve_cache_max_age_secs,
            "seconds after the retrieve, whatever the use")
            .when(limits),
    ]
}

fn boolean(name: &'static str, label: &'static str, value: bool, hint: &'static str) -> Field {
    Field { name, label, kind: Kind::Bool, value: value.to_string(), hint, when: &[] }
}

fn select(
    name: &'static str,
    label: &'static str,
    labels: &'static [&'static str],
    index: usize,
    hint: &'static str,
) -> Field {
    Field { name, label, kind: Kind::Select(labels), value: index.to_string(), hint, when: &[] }
}


// ── When each part of the form applies ───────────────────────────────────────
//
// The mode selectors decide most of it: an archive gateway has no DICOMWeb
// backend to configure, and a DICOMWeb-only frontend has no SCP. Hidden fields
// are still submitted, so switching a mode back and forth never loses what was
// typed for the other one.

/// `frontend.mode` values that run a DIMSE listener: "dimse" and "both".
const DIMSE_FRONTEND: When = &[Clause::SelectIn("frontend.mode", &[0, 2])];
/// `frontend.mode` values that run an HTTP listener: "dicom_web" and "both".
const DICOMWEB_FRONTEND: When = &[Clause::SelectIn("frontend.mode", &[1, 2])];

const ARCHIVE_BACKEND: When = &[Clause::SelectIn("backend.mode", &[0])];
const DICOMWEB_BACKEND: When = &[Clause::SelectIn("backend.mode", &[1])];
const DIMSE_BACKEND: When = &[Clause::SelectIn("backend.mode", &[2])];
const DIMSE_BACKEND_CACHE: When = &[
    Clause::SelectIn("backend.mode", &[2]),
    Clause::Checked("dimse_client.retrieve_cache"),
];
/// A binary DICOMweb server behind a frontend that offers JSON: where the
/// DICOMweb backend keeps a retrieve cache (plan 30).
const DICOMWEB_BACKEND_BINARY_JSON: When = &[
    Clause::SelectIn("backend.mode", &[1]),
    Clause::SelectIn("frontend.mode", &[1]),
    Clause::SelectIn("frontend.encoding", &[0, 2]),
    Clause::SelectIn("dw_backend.encoding", &[0]),
];
const DICOMWEB_BACKEND_CACHE: When = &[
    Clause::SelectIn("backend.mode", &[1]),
    Clause::SelectIn("frontend.mode", &[1]),
    Clause::SelectIn("frontend.encoding", &[0, 2]),
    Clause::SelectIn("dw_backend.encoding", &[0]),
    Clause::Checked("dw_backend.retrieve_cache"),
];
const ARCHIVE_BROWSER: When = &[
    Clause::SelectIn("backend.mode", &[0]),
    Clause::Checked("archive.browser"),
];

/// TLS to the DICOMWeb backend, so its certificate fields are worth showing.
const DICOMWEB_BACKEND_TLS: When = &[
    Clause::SelectIn("backend.mode", &[1]),
    Clause::Checked("dw_backend.use_tls"),
];
const DIMSE_BACKEND_TLS: When = &[
    Clause::SelectIn("backend.mode", &[2]),
    Clause::Checked("dimse_client.use_tls"),
];

/// FHIR needs the archive backend, and the rest of the section needs FHIR on.
const FHIR_ON: When = &[
    Clause::SelectIn("backend.mode", &[0]),
    Clause::Checked("fhir.enabled"),
];
const FHIR_LOCAL: When = &[
    Clause::SelectIn("backend.mode", &[0]),
    Clause::Checked("fhir.enabled"),
    Clause::SelectIn("fhir.mode", &[0]),
];
const FHIR_REMOTE: When = &[
    Clause::SelectIn("backend.mode", &[0]),
    Clause::Checked("fhir.enabled"),
    Clause::SelectIn("fhir.mode", &[1]),
];
const FHIR_OAUTH: When = &[
    Clause::SelectIn("backend.mode", &[0]),
    Clause::Checked("fhir.enabled"),
    Clause::SelectIn("fhir.mode", &[1]),
    Clause::Checked("fhir.oauth_enabled"),
];

const AUTH_ON: When = &[Clause::Checked("auth.enabled")];

const AUDIT_REPOSITORY: When = &[Clause::Checked("atna.repository")];
const AUDIT_SENDER: When = &[Clause::Checked("atna.sender")];
const AUDIT_SENDER_TLS: When = &[Clause::Checked("atna.sender"), Clause::SelectIn("atna.transport", &[0])];

/// One checkbox per entry of [`PERF_OPERATIONS`], in the same order.
///
/// Spelled out because field names are `&'static str`; a test pins each to
/// `performance.<id>` so the two lists cannot drift.
const PERF_FIELDS: [&str; 19] = [
    "performance.c_echo",
    "performance.c_find",
    "performance.c_get",
    "performance.c_move",
    "performance.c_store",
    "performance.qido_studies",
    "performance.qido_series",
    "performance.qido_instances",
    "performance.wado_study",
    "performance.wado_series",
    "performance.wado_instance",
    "performance.wado_metadata",
    "performance.wado_bulkdata",
    "performance.wado_frames",
    "performance.stow",
    "performance.delete",
    "performance.send_rs",
    "performance.changes",
    "performance.fhir",
];

/// One checkbox per service of each interface, in the order of
/// [`DimseService::ALL`], [`DicomWebService::FRONTEND`] and
/// [`DicomWebService::BACKEND`]. Spelled out for the same reason as
/// [`PERF_FIELDS`], and pinned by a test the same way.
const SCP_SERVICE_FIELDS: [&str; 5] = [
    "scp.service.c_echo",
    "scp.service.c_find",
    "scp.service.c_get",
    "scp.service.c_move",
    "scp.service.c_store",
];
const DICOMWEB_FRONTEND_SERVICE_FIELDS: [&str; 4] = [
    "frontend.service.qido",
    "frontend.service.wado",
    "frontend.service.stow",
    "frontend.service.send_rs",
];
const DIMSE_BACKEND_SERVICE_FIELDS: [&str; 5] = [
    "dimse_client.service.c_echo",
    "dimse_client.service.c_find",
    "dimse_client.service.c_get",
    "dimse_client.service.c_move",
    "dimse_client.service.c_store",
];
const DICOMWEB_BACKEND_SERVICE_FIELDS: [&str; 3] = [
    "dw_backend.service.qido",
    "dw_backend.service.wado",
    "dw_backend.service.stow",
];

/// Checkboxes for the services of one interface, ticked while enabled.
fn service_fields<T: Copy>(
    names: &[&'static str],
    services: &[T],
    id: fn(T) -> &'static str,
    label: fn(T) -> &'static str,
    switches: &ServiceSwitches,
) -> Vec<Field> {
    names
        .iter()
        .zip(services)
        .map(|(name, service)| {
            let hint = service_hint(name);
            boolean(name, label(*service), switches.is_enabled(id(*service)), hint)
        })
        .collect()
}

/// What switching a service off does beyond the obvious, where it is not.
fn service_hint(name: &str) -> &'static str {
    match name {
        "scp.service.c_store" => "storage classes stay negotiable while C-GET is on",
        "dimse_client.service.c_find" => "also stops the C-GET recovery of undelivered instances",
        "dimse_client.service.c_get" | "dimse_client.service.c_move" =>
            "with the retrieve method off, the other one is used",
        "dw_backend.service.qido" => "retrieves are then serial, never parallel",
        _ => "",
    }
}

/// Copy the submitted service checkboxes into `switches`.
fn apply_services<T: Copy>(
    switches: &mut ServiceSwitches,
    names: &[&str],
    services: &[T],
    id: fn(T) -> &'static str,
    form: &HashMap<String, String>,
) {
    for (name, service) in names.iter().zip(services) {
        switches.set_enabled(id(*service), form.contains_key(*name));
    }
}

/// Every editable field, grouped as the page lays them out.
pub fn sections(d: &ConfigDraft) -> Vec<Section> {
    vec![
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
        },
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
                list("scp.extra_sop_classes", "Extra SOP classes", &d.scp.extra_sop_classes,
                    "one UID per line — private storage classes to accept besides the built-in set"),
                boolean("scp.accept_unknown_sop_classes", "Accept unknown SOP classes",
                    d.scp.accept_unknown_sop_classes,
                    "accept every proposed abstract syntax; unsupported services are refused per request"),
                list("scp.compressed_transfer_syntaxes", "Compressed transfer syntaxes",
                    &d.scp.compressed_transfer_syntaxes,
                    "accepted besides Explicit and Implicit VR LE; only RLE Lossless (1.2.840.10008.1.2.5) \
                     for now, and accepted by default; empty accepts native syntaxes only"),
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
        },
        Section {
            key: PIPELINES_KEY,
            group: Group::Frontend,
            title: "Pipelines",
            reason: "Only when the Frontend Mode is “dimse” or “both”",
            when: DIMSE_FRONTEND,
            note: "Extra AE titles whose instances run through a script on their way to the backend (alpha). Associations to any other AE title are not affected.",
            fields: Vec::new(),
            subsection: None,
        },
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
        },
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
        },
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
        },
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
        },
        Section {
            key: "backend.mode",
            group: Group::Backend,
            title: "Mode",
            reason: "",
            when: &[],
            note: "Where this gateway sends what it accepts.",
            fields: vec![
                select("backend.mode", "Mode", BACKEND_MODES, d.backend.mode, ""),
            ],
            subsection: None,
        },
        Section {
            key: "backend.dimse",
            group: Group::Backend,
            title: "DIMSE Backend",
            reason: "Only when the Backend Mode is “dimse”",
            when: DIMSE_BACKEND,
            note: "Used when the Backend Mode is \"dimse\".",
            fields: vec![
                text("dimse_client.host", "Host", &d.dimse_client.host, ""),
                number("dimse_client.port", "Port", &d.dimse_client.port, ""),
                text("dimse_client.calling_aet", "Calling AE title", &d.dimse_client.calling_aet, ""),
                text("dimse_client.called_aet", "Called AE title", &d.dimse_client.called_aet, ""),
                number("dimse_client.max_connections", "Max connections", &d.dimse_client.max_connections, ""),
                number("dimse_client.acquire_timeout_secs", "Acquire timeout",
                    &d.dimse_client.acquire_timeout_secs, "seconds"),
                number("dimse_client.max_pdu", "Max PDU length", &d.dimse_client.max_pdu, "bytes"),
                number("dimse_client.parallel_retrieve_threshold", "Parallel retrieve from",
                    &d.dimse_client.parallel_retrieve_threshold, "instances (0 = never)"),
                number("dimse_client.retrieve_associations", "Retrieve associations",
                    &d.dimse_client.retrieve_associations, ""),
                number("dimse_client.idle_association_secs", "Keep idle associations",
                    &d.dimse_client.idle_association_secs, "seconds, C-FIND/C-ECHO (0 = never)"),
                select("dimse_client.retrieve_method", "Retrieve method", RETRIEVE_METHODS,
                    d.dimse_client.retrieve_method, ""),
                text("dimse_client.move_aet", "C-MOVE destination AE", &d.dimse_client.move_aet, "")
                    .when(&[Clause::SelectIn("backend.mode", &[2]), Clause::SelectIn("dimse_client.retrieve_method", &[1])]),
                number("dimse_client.move_port", "C-MOVE listen port", &d.dimse_client.move_port, "")
                    .when(&[Clause::SelectIn("backend.mode", &[2]), Clause::SelectIn("dimse_client.retrieve_method", &[1])]),
                list("dimse_client.extra_sop_classes", "Extra SOP classes", &d.dimse_client.extra_sop_classes,
                    "one UID per line — private storage classes to propose besides the built-in set"),
            ].into_iter().chain(retrieve_cache_fields(
                ["dimse_client.retrieve_cache", "dimse_client.retrieve_cache_max_bytes",
                 "dimse_client.retrieve_cache_idle_secs", "dimse_client.retrieve_cache_max_age_secs"],
                &d.dimse_client.cache, DIMSE_BACKEND, DIMSE_BACKEND_CACHE,
            )).chain([
                secret("dimse_client.auth_token", "Bearer token", &d.dimse_client.auth_token,
                    "presented when a client cannot authenticate itself; can be replaced at runtime via the admin API \
                     ([admin] allow_token_api) — a runtime token is not shown here and is lost on restart"),
                boolean("dimse_client.use_tls", "Use TLS", d.dimse_client.use_tls, ""),
                text("dimse_client.tls_server_name", "Server name", &d.dimse_client.tls_server_name, "").when(DIMSE_BACKEND_TLS),
                path("dimse_client.tls_ca_cert", "CA certificate", &d.dimse_client.tls_ca_cert, "").when(DIMSE_BACKEND_TLS),
                path("dimse_client.tls_client_cert", "Client certificate", &d.dimse_client.tls_client_cert, "").when(DIMSE_BACKEND_TLS),
                path("dimse_client.tls_client_key", "Client key", &d.dimse_client.tls_client_key, "").when(DIMSE_BACKEND_TLS),
            ]).collect(),
            subsection: Some(Subsection {
                title: "Services",
                note: "The gateway never asks the PACS for an unticked service; an operation \
                       that needs one fails.",
                fields: service_fields(&DIMSE_BACKEND_SERVICE_FIELDS, &DimseService::ALL,
                    DimseService::id, DimseService::label, &d.dimse_client.services),
            }),
        },
        Section {
            key: "backend.dicomweb",
            group: Group::Backend,
            title: "DICOMWeb Backend",
            reason: "Only when the Backend Mode is “dicom_web”",
            when: DICOMWEB_BACKEND,
            note: "Used when the Backend Mode is \"dicom_web\".",
            fields: vec![
                text("dw_backend.endpoint", "Endpoint", &d.dw_backend.endpoint, ""),
                text("dw_backend.path", "Path", &d.dw_backend.path, ""),
                secret("dw_backend.auth_token", "Bearer token", &d.dw_backend.auth_token,
                    "presented when a client cannot authenticate itself; can be replaced at runtime via the admin API \
                     ([admin] allow_token_api) — a runtime token is not shown here and is lost on restart"),
                boolean("dw_backend.use_tls", "Use TLS", d.dw_backend.use_tls, ""),
                text("dw_backend.tls_server_name", "Server name", &d.dw_backend.tls_server_name, "").when(DICOMWEB_BACKEND_TLS),
                path("dw_backend.tls_ca_cert", "CA certificate", &d.dw_backend.tls_ca_cert, "").when(DICOMWEB_BACKEND_TLS),
                path("dw_backend.tls_client_cert", "Client certificate", &d.dw_backend.tls_client_cert, "").when(DICOMWEB_BACKEND_TLS),
                path("dw_backend.tls_client_key", "Client key", &d.dw_backend.tls_client_key, "").when(DICOMWEB_BACKEND_TLS),
                number("dw_backend.parallel_retrieve_threshold", "Parallel retrieve threshold",
                    &d.dw_backend.parallel_retrieve_threshold, "blank disables parallel retrieval"),
                number("dw_backend.max_parallel_connections", "Max parallel connections",
                    &d.dw_backend.max_parallel_connections, ""),
                select("dw_backend.encoding", "Encoding", BACKEND_ENCODINGS, d.dw_backend.encoding,
                    "binary exchanges Part-10 as it is; json retrieves via metadata and bulk data and \
                     stores via JSON STOW-RS, converting each instance — not byte-identical \
                     (DS formatting, character set)"),
                number("dw_backend.acquire_timeout_secs", "Acquire timeout",
                    &d.dw_backend.acquire_timeout_secs, "seconds"),
            ].into_iter().chain(retrieve_cache_fields(
                ["dw_backend.retrieve_cache", "dw_backend.retrieve_cache_max_bytes",
                 "dw_backend.retrieve_cache_idle_secs", "dw_backend.retrieve_cache_max_age_secs"],
                &d.dw_backend.cache, DICOMWEB_BACKEND_BINARY_JSON, DICOMWEB_BACKEND_CACHE,
            )).collect(),
            subsection: Some(Subsection {
                title: "Services",
                note: "The gateway never asks the server for an unticked service; an operation \
                       that needs one fails.",
                fields: service_fields(&DICOMWEB_BACKEND_SERVICE_FIELDS,
                    &DicomWebService::BACKEND, DicomWebService::id, DicomWebService::label,
                    &d.dw_backend.services),
            }),
        },
        Section {
            key: "backend.archive",
            group: Group::Backend,
            title: "Archive",
            reason: "Only when the Backend Mode is “archive”",
            when: ARCHIVE_BACKEND,
            note: "Used when the Backend Mode is \"archive\".",
            fields: vec![
                path("archive.dir", "Directory", &d.archive.dir, ""),
                boolean("archive.accept_any_aet", "Accept any AE title", d.archive.accept_any_aet,
                    "off admits only the allowed callers below"),
                boolean("archive.allow_delete", "Allow delete", d.archive.allow_delete, ""),
                boolean("archive.allow_patient_edit", "Allow patient editing", d.archive.allow_patient_edit,
                    "correct, merge and move patients on the Patients page"),
                boolean("archive.changes", "Change feed", d.archive.changes, ""),
                number("archive.changes_retain", "Change entries kept", &d.archive.changes_retain,
                    "0 keeps them all"),
            ],
            subsection: Some(Subsection {
                title: "Archive browser",
                note: "A page on its own port that searches the archive by patient name or ID, \
                       shows patient → study → series → instance, and can send, delete and \
                       show the content of what it finds; deleting follows Allow delete \
                       above. There is no login: anyone who can reach its address can read \
                       and delete every study, so keep it on loopback.",
                fields: vec![
                    boolean("archive.browser", "Serve the browser", d.archive.browser, ""),
                    text("archive.browser_bind_addr", "Address", &d.archive.browser_bind_addr,
                        "address:port").when(ARCHIVE_BROWSER),
                ],
            }),
        },
        Section {
            key: "logging",
            group: Group::Logging,
            title: "Logging",
            reason: "",
            when: &[],
            note: "",
            fields: vec![
                select("log.level", "Level", LOG_LEVELS, d.log.level, ""),
                boolean("log.file", "Write log files", d.log.file, ""),
            ],
            subsection: None,
        },
        Section {
            key: "logging.performance",
            group: Group::Logging,
            title: "Performance",
            reason: "",
            when: &[],
            note: "Operations the Performance tab records. The change feed is off by default: \
                   clients poll it continuously. The tab itself can switch a kind on or off \
                   until the next restart.",
            fields: PERF_FIELDS
                .iter()
                .zip(PERF_OPERATIONS)
                .map(|(name, op)| boolean(name, op.label, d.performance.is_recorded(op.id), ""))
                .collect(),
            subsection: None,
        },
        Section {
            key: "logging.audit",
            group: Group::Logging,
            title: "Audit trail",
            reason: "",
            when: &[],
            note: "IHE ATNA audit records of every operation on patient data and every security \
                   event. Saving this page is itself recorded, including switching the audit \
                   trail off. Records are read on the Audit page; with mutual TLS required, \
                   only by accounts with audit_reader = true in the configuration file.",
            fields: vec![
                boolean("atna.enforce", "Require mutual TLS (ITI-19)", d.atna.enforce,
                    "refuse to save or start unless every connection carrying patient data is TLS \
                     with client certificates; the save names each one that is not. Also limits \
                     the Audit page to audit_reader accounts"),
                text("atna.audit_source_id", "Audit source ID", &d.atna.audit_source_id,
                    "names this gateway in every record; blank uses the Name, else the host name"),
                text("atna.enterprise_site_id", "Site", &d.atna.enterprise_site_id, "e.g. the hospital's name"),
                boolean("atna.repository", "Keep an audit repository", d.atna.repository,
                    "store the records in this gateway, searchable on the Audit page"),
                path("atna.repository_db", "Database", &d.atna.repository_db,
                    "blank: audit/<instance>.db next to the configuration").when(AUDIT_REPOSITORY),
                number("atna.retain_days", "Keep records for", &d.atna.retain_days,
                    "days; 0 keeps them all").when(AUDIT_REPOSITORY),
                text("atna.listen_tls", "Receive over TLS", &d.atna.listen_tls,
                    "address:port, e.g. 0.0.0.0:6514; other systems send their records here (ITI-20). \
                     Uses the frontend certificate and requires a client certificate from the \
                     frontend's client CA. Blank: do not receive").when(AUDIT_REPOSITORY),
                text("atna.listen_udp", "Receive over UDP", &d.atna.listen_udp,
                    "address:port, e.g. 0.0.0.0:514; neither encrypted nor authenticated, refused \
                     with mutual TLS required. Blank: do not receive").when(AUDIT_REPOSITORY),
                text("atna.allowed_networks", "Accept senders from", &d.atna.allowed_networks,
                    "networks, comma separated, e.g. 10.20.0.0/16, 192.0.2.7; blank accepts every \
                     sender").when(AUDIT_REPOSITORY),
            ],
            subsection: Some(Subsection {
                title: "Send to an Audit Record Repository",
                note: "Every record is also sent as syslog (ITI-20). Records wait in a spool \
                       on disk while the repository cannot be reached and are sent once it can.",
                fields: vec![
                    boolean("atna.sender", "Send records", d.atna.sender, ""),
                    text("atna.host", "Host", &d.atna.host, "").when(AUDIT_SENDER),
                    number("atna.port", "Port", &d.atna.port, "blank: 6514 for TLS, 514 for UDP").when(AUDIT_SENDER),
                    select("atna.transport", "Transport", AUDIT_TRANSPORTS, d.atna.transport,
                        "tls is RFC 5425; udp (RFC 5426) is neither encrypted nor authenticated").when(AUDIT_SENDER),
                    path("atna.tls_ca_cert", "CA certificate", &d.atna.tls_ca_cert,
                        "the repository's CA or certificate; blank trusts the system store").when(AUDIT_SENDER_TLS),
                    path("atna.tls_client_cert", "Client certificate", &d.atna.tls_client_cert,
                        "blank presents the frontend's TLS certificate").when(AUDIT_SENDER_TLS),
                    path("atna.tls_client_key", "Client key", &d.atna.tls_client_key, "").when(AUDIT_SENDER_TLS),
                    number("atna.spool_max_bytes", "Spool size", &d.atna.spool_max_bytes,
                        "bytes; beyond it new records are not sent, and that is itself recorded").when(AUDIT_SENDER),
                ],
            }),
        },
        Section {
            key: "general",
            group: Group::General,
            title: "General",
            reason: "",
            when: &[],
            note: "",
            fields: vec![
                text("name", "Name", &d.name,
                    "Shown on this instance's web pages next to the configuration file name"),
                boolean("render.enabled", "Render images", d.render.enabled,
                    "decode pixel data to JPEG/PNG for viewing (archive browser, WADO-RS /rendered); off saves CPU and memory"),
            ],
            subsection: None,
        },
    ]
}

/// Copy submitted values into the draft.
///
/// Unchecked checkboxes are not submitted at all, so every boolean is read as
/// "present means true" rather than looked up for a value.
pub fn apply(d: &mut ConfigDraft, form: &HashMap<String, String>) {
    let s = |key: &str| form.get(key).cloned();
    let b = |key: &str| form.contains_key(key);
    let i = |key: &str| form.get(key).and_then(|v| v.parse::<usize>().ok());

    macro_rules! text_field {
        ($key:literal => $($field:tt)+) => {
            if let Some(v) = s($key) { d.$($field)+ = v; }
        };
    }
    macro_rules! index_field {
        ($key:literal, $labels:expr => $($field:tt)+) => {
            if let Some(v) = i($key) && v < $labels.len() { d.$($field)+ = v; }
        };
    }

    text_field!("name" => name);
    d.render.enabled = b("render.enabled");
    index_field!("frontend.mode", FRONTEND_MODES => frontend.mode);
    text_field!("scp.ae_title" => scp.ae_title);
    text_field!("scp.host" => scp.host);
    text_field!("scp.port" => scp.port);
    text_field!("scp.max_pdu" => scp.max_pdu);
    text_field!("scp.max_assoc" => scp.max_assoc);
    text_field!("scp.max_assoc_per_peer" => scp.max_assoc_per_peer);
    text_field!("scp.idle_timeout_secs" => scp.idle_timeout_secs);
    text_field!("scp.extra_sop_classes" => scp.extra_sop_classes);
    d.scp.accept_unknown_sop_classes = b("scp.accept_unknown_sop_classes");
    text_field!("scp.compressed_transfer_syntaxes" => scp.compressed_transfer_syntaxes);
    text_field!("scp.cmove_associations" => scp.cmove_associations);

    text_field!("frontend.bind_addr" => frontend.bind_addr);
    text_field!("frontend.path" => frontend.path);
    text_field!("frontend.max_concurrent_requests" => frontend.max_concurrent_requests);
    text_field!("frontend.max_concurrent_requests_per_client" => frontend.max_concurrent_requests_per_client);
    text_field!("frontend.public_url" => frontend.public_url);
    text_field!("frontend.cors_allowed_origins" => frontend.cors_allowed_origins);
    index_field!("frontend.encoding", FRONTEND_ENCODINGS => frontend.encoding);

    text_field!("frontend.tls_cert" => frontend.tls_cert);
    text_field!("frontend.tls_key" => frontend.tls_key);
    text_field!("frontend.tls_client_ca" => frontend.tls_client_ca);
    text_field!("frontend.tls_crl" => frontend.tls_crl);
    index_field!("frontend.tls_version_mode", FRONTEND_TLS_VERSION_MODE_LABELS => frontend.tls_version_mode);
    index_field!("frontend.tls_client_auth_dimse", FRONTEND_CLIENT_AUTH_MODES => frontend.tls_client_auth_dimse);
    index_field!("frontend.tls_client_auth_dicomweb", FRONTEND_CLIENT_AUTH_MODES => frontend.tls_client_auth_dicomweb);
    d.frontend.tls_dimse_enabled = b("frontend.tls_dimse_enabled");
    d.frontend.tls_dicomweb_enabled = b("frontend.tls_dicomweb_enabled");

    index_field!("backend.mode", BACKEND_MODES => backend.mode);

    text_field!("archive.dir" => archive.dir);
    text_field!("archive.changes_retain" => archive.changes_retain);
    d.archive.accept_any_aet = b("archive.accept_any_aet");
    d.archive.allow_delete = b("archive.allow_delete");
    d.archive.allow_patient_edit = b("archive.allow_patient_edit");
    d.archive.changes = b("archive.changes");
    d.archive.browser = b("archive.browser");
    text_field!("archive.browser_bind_addr" => archive.browser_bind_addr);

    text_field!("dw_backend.endpoint" => dw_backend.endpoint);
    text_field!("dw_backend.path" => dw_backend.path);
    text_field!("dw_backend.auth_token" => dw_backend.auth_token);
    text_field!("dw_backend.tls_server_name" => dw_backend.tls_server_name);
    text_field!("dw_backend.tls_ca_cert" => dw_backend.tls_ca_cert);
    text_field!("dw_backend.tls_client_cert" => dw_backend.tls_client_cert);
    text_field!("dw_backend.tls_client_key" => dw_backend.tls_client_key);
    text_field!("dw_backend.parallel_retrieve_threshold" => dw_backend.parallel_retrieve_threshold);
    text_field!("dw_backend.max_parallel_connections" => dw_backend.max_parallel_connections);
    text_field!("dw_backend.acquire_timeout_secs" => dw_backend.acquire_timeout_secs);
    d.dw_backend.use_tls = b("dw_backend.use_tls");
    index_field!("dw_backend.encoding", BACKEND_ENCODINGS => dw_backend.encoding);
    d.dw_backend.cache.retrieve_cache = b("dw_backend.retrieve_cache");
    text_field!("dw_backend.retrieve_cache_max_bytes" => dw_backend.cache.retrieve_cache_max_bytes);
    text_field!("dw_backend.retrieve_cache_idle_secs" => dw_backend.cache.retrieve_cache_idle_secs);
    text_field!("dw_backend.retrieve_cache_max_age_secs" => dw_backend.cache.retrieve_cache_max_age_secs);

    text_field!("dimse_client.host" => dimse_client.host);
    text_field!("dimse_client.port" => dimse_client.port);
    text_field!("dimse_client.calling_aet" => dimse_client.calling_aet);
    text_field!("dimse_client.called_aet" => dimse_client.called_aet);
    text_field!("dimse_client.max_connections" => dimse_client.max_connections);
    text_field!("dimse_client.acquire_timeout_secs" => dimse_client.acquire_timeout_secs);
    text_field!("dimse_client.max_pdu" => dimse_client.max_pdu);
    text_field!("dimse_client.parallel_retrieve_threshold" => dimse_client.parallel_retrieve_threshold);
    text_field!("dimse_client.retrieve_associations" => dimse_client.retrieve_associations);
    text_field!("dimse_client.idle_association_secs" => dimse_client.idle_association_secs);
    text_field!("dimse_client.move_aet" => dimse_client.move_aet);
    text_field!("dimse_client.move_port" => dimse_client.move_port);
    text_field!("dimse_client.auth_token" => dimse_client.auth_token);
    text_field!("dimse_client.extra_sop_classes" => dimse_client.extra_sop_classes);
    d.dimse_client.cache.retrieve_cache = b("dimse_client.retrieve_cache");
    text_field!("dimse_client.retrieve_cache_max_bytes" => dimse_client.cache.retrieve_cache_max_bytes);
    text_field!("dimse_client.retrieve_cache_idle_secs" => dimse_client.cache.retrieve_cache_idle_secs);
    text_field!("dimse_client.retrieve_cache_max_age_secs" => dimse_client.cache.retrieve_cache_max_age_secs);
    text_field!("dimse_client.tls_server_name" => dimse_client.tls_server_name);
    text_field!("dimse_client.tls_ca_cert" => dimse_client.tls_ca_cert);
    text_field!("dimse_client.tls_client_cert" => dimse_client.tls_client_cert);
    text_field!("dimse_client.tls_client_key" => dimse_client.tls_client_key);
    index_field!("dimse_client.retrieve_method", RETRIEVE_METHODS => dimse_client.retrieve_method);
    d.dimse_client.use_tls = b("dimse_client.use_tls");

    text_field!("fhir.path" => fhir.path);
    text_field!("fhir.dicomweb_host" => fhir.dicomweb_host);
    text_field!("fhir.endpoint" => fhir.endpoint);
    text_field!("fhir.tls_ca_cert" => fhir.tls_ca_cert);
    text_field!("fhir.tls_client_cert" => fhir.tls_client_cert);
    text_field!("fhir.tls_client_key" => fhir.tls_client_key);
    text_field!("fhir.token_endpoint" => fhir.token_endpoint);
    text_field!("fhir.oauth_tls_ca_cert" => fhir.oauth_tls_ca_cert);
    text_field!("fhir.client_id" => fhir.client_id);
    text_field!("fhir.client_secret" => fhir.client_secret);
    index_field!("fhir.mode", FHIR_MODES => fhir.mode);
    d.fhir.enabled = b("fhir.enabled");
    d.fhir.oauth_enabled = b("fhir.oauth_enabled");

    text_field!("auth.secret_key" => auth.secret_key);
    index_field!("auth.mode", AUTH_MODES => auth.mode);
    d.auth.enabled = b("auth.enabled");
    // Only on the form while authentication is on; a form without it (auth
    // off) must not flip the stored value.
    if form.contains_key("auth.enabled") {
        d.auth.bind_identity = b("auth.bind_identity");
    }

    index_field!("log.level", LOG_LEVELS => log.level);
    d.log.file = b("log.file");

    d.atna.enforce = b("atna.enforce");
    text_field!("atna.audit_source_id" => atna.audit_source_id);
    text_field!("atna.enterprise_site_id" => atna.enterprise_site_id);
    d.atna.repository = b("atna.repository");
    text_field!("atna.repository_db" => atna.repository_db);
    text_field!("atna.retain_days" => atna.retain_days);
    text_field!("atna.listen_tls" => atna.listen_tls);
    text_field!("atna.listen_udp" => atna.listen_udp);
    text_field!("atna.allowed_networks" => atna.allowed_networks);
    d.atna.sender = b("atna.sender");
    text_field!("atna.host" => atna.host);
    text_field!("atna.port" => atna.port);
    index_field!("atna.transport", AUDIT_TRANSPORTS => atna.transport);
    text_field!("atna.tls_ca_cert" => atna.tls_ca_cert);
    text_field!("atna.tls_client_cert" => atna.tls_client_cert);
    text_field!("atna.tls_client_key" => atna.tls_client_key);
    text_field!("atna.spool_max_bytes" => atna.spool_max_bytes);

    for (name, op) in PERF_FIELDS.iter().zip(PERF_OPERATIONS) {
        d.performance.set_recorded(op.id, b(name));
    }

    apply_services(&mut d.scp.services, &SCP_SERVICE_FIELDS, &DimseService::ALL, DimseService::id, form);
    apply_services(&mut d.frontend.services, &DICOMWEB_FRONTEND_SERVICE_FIELDS,
        &DicomWebService::FRONTEND, DicomWebService::id, form);
    apply_services(&mut d.dimse_client.services, &DIMSE_BACKEND_SERVICE_FIELDS,
        &DimseService::ALL, DimseService::id, form);
    apply_services(&mut d.dw_backend.services, &DICOMWEB_BACKEND_SERVICE_FIELDS,
        &DicomWebService::BACKEND, DicomWebService::id, form);

    apply_move_destinations(d, form);
    apply_allowed_callers(d, form);
    apply_pipelines(d, form);
}

/// Key of the Pipelines sub-tab, which the page renders the pipeline cards in.
pub const PIPELINES_KEY: &str = "frontend.pipelines";

/// Prefix of the repeating pipeline fields: `pipeline.<row>.<field>`.
///
/// A row's parameters arrive in one of two shapes. For a script that
/// declares them, `pipeline.<row>.declared` is set and each is its own field,
/// `pipeline.<row>.param.<kind>.<name>`; a checkbox also has a marker
/// `pipeline.<row>.bool.<name>`, since an unticked one is not submitted. For
/// any other script, `pipeline.<row>.params` holds the table as TOML text.
pub const PIPELINE_PREFIX: &str = "pipeline";

/// Rebuild the pipelines from the submitted rows.
fn apply_pipelines(d: &mut ConfigDraft, form: &HashMap<String, String>) {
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

/// Prefix of the repeating C-MOVE destination fields: `move_dest.<row>.<field>`.
pub const MOVE_DEST_PREFIX: &str = "move_dest";

/// Prefix of the repeating archive caller fields: `archive.caller.<row>.<field>`.
pub const CALLER_PREFIX: &str = "archive.caller";

/// Hidden field rendered with every repeating list, rows or not.
///
/// Without it, a list emptied on screen posts nothing at all, which reads
/// exactly like a form that was never rendered with the list — so removing the
/// last entry and saving would quietly bring it back from the file.
pub fn list_marker(prefix: &str) -> String {
    format!("{prefix}.listed")
}

/// The submitted rows of one repeating list, each as its fields in order.
///
/// `None` when the form carries neither the list's marker nor any of its rows:
/// that form was not rendered with the list (a probe post, say), and must not
/// be read as "delete them all". The rows are read by position until one is
/// missing, so the list the operator sees is the list that is saved —
/// including the removal of a row, which simply stops being submitted.
fn submitted_rows<const N: usize>(
    form: &HashMap<String, String>,
    prefix: &str,
    fields: [&str; N],
) -> Option<Vec<[String; N]>> {
    let row_start = format!("{prefix}.");
    if !form.keys().any(|k| k.starts_with(&row_start)) {
        return None;
    }

    let mut rows = Vec::new();
    for row in 0.. {
        let values = fields.map(|name| form.get(&format!("{prefix}.{row}.{name}")).cloned());
        if values.iter().all(Option::is_none) {
            break;
        }
        rows.push(values.map(Option::unwrap_or_default));
    }
    Some(rows)
}

/// Rebuild the C-MOVE destination list from the submitted rows.
fn apply_move_destinations(d: &mut ConfigDraft, form: &HashMap<String, String>) {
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

/// Rebuild the archive's allowed callers from the submitted rows.
fn apply_allowed_callers(d: &mut ConfigDraft, form: &HashMap<String, String>) {
    let Some(rows) = submitted_rows(form, CALLER_PREFIX, ["aet", "ip"]) else {
        return;
    };
    d.archive.allowed_callers = rows
        .into_iter()
        .map(|[aet, ip]| AllowedCallerEdit { ip, aet })
        .collect();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A field that is rendered but not applied would silently discard what the
    /// operator typed, which is worse than not offering it at all.
    #[test]
    fn every_rendered_field_is_also_applied() {
        let mut before = ConfigDraft::new();
        // Distinct, non-default values so an unapplied field cannot pass by
        // coincidentally already holding what we set.
        let mut form = HashMap::new();
        for section in sections(&before) {
            for field in section.all_fields() {
                let submitted = match field.kind {
                    Kind::Bool => "on".to_string(),
                    Kind::Select(labels) => (labels.len() - 1).to_string(),
                    Kind::Number => "7".to_string(),
                    _ => format!("value-for-{}", field.name),
                };
                form.insert(field.name.to_string(), submitted);
            }
        }

        apply(&mut before, &form);

        for section in sections(&before) {
            for field in section.all_fields() {
                let expected = form.get(field.name).expect("every field was submitted");
                match field.kind {
                    Kind::Bool => assert_eq!(field.value, "true", "{} was not applied", field.name),
                    _ => assert_eq!(&field.value, expected, "{} was not applied", field.name),
                }
            }
        }
    }

    #[test]
    fn performance_fields_follow_the_operation_table() {
        assert_eq!(PERF_FIELDS.len(), PERF_OPERATIONS.len());
        for (name, op) in PERF_FIELDS.iter().zip(PERF_OPERATIONS) {
            assert_eq!(*name, format!("performance.{}", op.id));
        }
    }

    #[test]
    fn service_fields_follow_the_service_tables() {
        let pin = |names: &[&str], prefix: &str, ids: Vec<&str>| {
            assert_eq!(names.len(), ids.len(), "{prefix}");
            for (name, id) in names.iter().zip(ids) {
                assert_eq!(*name, format!("{prefix}.service.{id}"));
            }
        };
        let dimse = DimseService::ALL.iter().map(|s| s.id()).collect::<Vec<_>>();
        pin(&SCP_SERVICE_FIELDS, "scp", dimse.clone());
        pin(&DIMSE_BACKEND_SERVICE_FIELDS, "dimse_client", dimse);
        pin(&DICOMWEB_FRONTEND_SERVICE_FIELDS, "frontend",
            DicomWebService::FRONTEND.iter().map(|s| s.id()).collect());
        pin(&DICOMWEB_BACKEND_SERVICE_FIELDS, "dw_backend",
            DicomWebService::BACKEND.iter().map(|s| s.id()).collect());
    }

    #[test]
    fn an_unticked_service_is_disabled_and_a_ticked_one_enabled() {
        let mut draft = ConfigDraft::new();
        draft.dw_backend.services.disabled = vec!["wado".to_string()];
        let mut form = HashMap::new();
        for name in SCP_SERVICE_FIELDS.iter().chain(&DICOMWEB_BACKEND_SERVICE_FIELDS) {
            form.insert(name.to_string(), "on".to_string());
        }
        form.remove("scp.service.c_get");
        form.remove("dw_backend.service.stow");

        apply(&mut draft, &form);

        assert_eq!(draft.scp.services.disabled, ["c_get"]);
        assert_eq!(draft.dw_backend.services.disabled, ["stow"], "WADO-RS ticked back on");
    }

    #[test]
    fn an_unticked_operation_is_excluded_from_recording() {
        let mut draft = ConfigDraft::new();
        let mut form = HashMap::new();
        for name in PERF_FIELDS {
            form.insert(name.to_string(), "on".to_string());
        }
        form.remove("performance.c_echo");

        apply(&mut draft, &form);

        assert_eq!(draft.performance.exclude, ["c_echo"], "the change feed ticked back on, C-ECHO off");
    }

    #[test]
    fn the_render_checkbox_sits_in_general_and_parses() {
        let mut draft = ConfigDraft::new();
        assert!(draft.render.enabled, "rendering is on by default");
        let general = sections(&draft).into_iter().find(|s| s.key == "general").unwrap();
        assert!(general.all_fields().any(|f| f.name == "render.enabled"));

        apply(&mut draft, &HashMap::new());
        assert!(!draft.render.enabled, "unticked");
        apply(&mut draft, &HashMap::from([("render.enabled".to_string(), "on".to_string())]));
        assert!(draft.render.enabled);
    }

    #[test]
    fn an_absent_checkbox_reads_as_off() {
        let mut draft = ConfigDraft::new();
        draft.archive.accept_any_aet = true;
        draft.log.file = true;

        apply(&mut draft, &HashMap::new());

        assert!(!draft.archive.accept_any_aet, "an unchecked box is simply not submitted");
        assert!(!draft.log.file);
    }

    /// A select index past the end of its label table would panic in `apply`
    /// on the library side, which is a denial of service from a form post.
    #[test]
    fn an_out_of_range_select_is_ignored() {
        let mut draft = ConfigDraft::new();
        let original = draft.frontend.mode;

        let mut form = HashMap::new();
        form.insert("frontend.mode".to_string(), "99".to_string());
        form.insert("log.level".to_string(), "not-a-number".to_string());
        apply(&mut draft, &form);

        assert_eq!(draft.frontend.mode, original);
        assert_eq!(draft.log.level, 2);
    }

    #[test]
    fn an_absent_text_field_leaves_the_draft_alone() {
        // A partial post must not blank out fields it did not carry.
        let mut draft = ConfigDraft::new();
        draft.scp.ae_title = "KEEP-ME".to_string();
        apply(&mut draft, &HashMap::new());
        assert_eq!(draft.scp.ae_title, "KEEP-ME");
    }
}

#[cfg(test)]
mod relevance_tests {
    use super::*;

    /// `(keys of the selectable tabs, names of the fields visible inside them)`.
    ///
    /// Keys, not titles: an assertion spelled as a prose title goes quietly
    /// vacuous the moment the tab is reworded, which is how the probe buttons
    /// managed to stop rendering without a single test noticing.
    fn visible(d: &ConfigDraft) -> (Vec<&'static str>, Vec<&'static str>) {
        let values = values(d);
        let mut enabled_tabs = Vec::new();
        let mut shown_fields = Vec::new();
        for section in sections(d) {
            if !holds(section.when, &values) {
                continue;
            }
            enabled_tabs.push(section.key);
            for field in section.all_fields() {
                if holds(field.when, &values) {
                    shown_fields.push(field.name);
                }
            }
        }
        (enabled_tabs, shown_fields)
    }

    /// A greyed-out tab has to say why, or it is just a dead control.
    #[test]
    fn every_conditional_section_explains_itself() {
        for section in sections(&ConfigDraft::new()) {
            if section.when.is_empty() {
                continue;
            }
            assert!(
                !section.reason.is_empty(),
                "{} can be unavailable but offers no reason",
                section.title
            );
        }
    }

    /// The tab bar must never end up with nothing selectable.
    #[test]
    fn some_tab_is_always_available() {
        for frontend in 0..3 {
            for backend in 0..3 {
                let mut d = ConfigDraft::new();
                d.frontend.mode = frontend;
                d.backend.mode = backend;
                let (tabs, _) = visible(&d);
                assert!(
                    !tabs.is_empty(),
                    "frontend {frontend} / backend {backend} left no tab open"
                );
            }
        }
    }

    /// Keys address panels and round-trip through the form, so a duplicate
    /// would open two panels at once — and titles are no longer unique, since
    /// both Frontend and Backend have a "Mode".
    #[test]
    fn every_section_key_is_unique() {
        let sections = sections(&ConfigDraft::new());
        let mut keys: Vec<&str> = sections.iter().map(|s| s.key).collect();
        keys.sort_unstable();
        let count = keys.len();
        keys.dedup();
        assert_eq!(keys.len(), count, "duplicate section key");
    }

    /// Each group has to hold something openable whatever the modes are, or its
    /// top-level tab would be a dead control.
    #[test]
    fn every_group_always_has_an_available_section() {
        for frontend in 0..3 {
            for backend in 0..3 {
                let mut d = ConfigDraft::new();
                d.frontend.mode = frontend;
                d.backend.mode = backend;
                let values = values(&d);
                for group in Group::ALL {
                    assert!(
                        sections(&d)
                            .iter()
                            .any(|s| s.group == group && holds(s.when, &values)),
                        "{} is empty at frontend {frontend} / backend {backend}",
                        group.title()
                    );
                }
            }
        }
    }

    /// The sub-tabs, in the order the operator reads them.
    #[test]
    fn sections_are_grouped_in_reading_order() {
        let sections = sections(&ConfigDraft::new());
        let of = |group: Group| -> Vec<&str> {
            sections.iter().filter(|s| s.group == group).map(|s| s.title).collect()
        };

        assert_eq!(
            of(Group::Frontend),
            ["Mode", "DIMSE Frontend", "Pipelines", "DICOMWeb Frontend", "FHIR", "Authentication", "TLS"]
        );
        assert_eq!(
            of(Group::Backend),
            ["Mode", "DIMSE Backend", "DICOMWeb Backend", "Archive"]
        );
        assert_eq!(of(Group::Logging), ["Logging", "Performance", "Audit trail"]);
        assert_eq!(of(Group::General), ["General"]);

        // Grouped, not interleaved: the renderer emits one sub-nav per group by
        // filtering this list, so a stray section would land in the wrong bar.
        let order: Vec<&str> = sections.iter().map(|s| s.group.key()).collect();
        let mut seen: Vec<&str> = Vec::new();
        for key in order {
            if seen.last() != Some(&key) {
                assert!(!seen.contains(&key), "{key} sections are split apart");
                seen.push(key);
            }
        }
    }

    #[test]
    fn an_archive_gateway_shows_no_backend_it_does_not_use() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 0; // archive
        let (shown, _) = visible(&d);
        assert!(shown.contains(&"backend.archive"));
        assert!(!shown.contains(&"backend.dicomweb"));
        assert!(!shown.contains(&"backend.dimse"));
    }

    #[test]
    fn each_backend_mode_shows_exactly_its_own_section() {
        for (mode, expected) in [
            (0, "backend.archive"),
            (1, "backend.dicomweb"),
            (2, "backend.dimse"),
        ] {
            let mut d = ConfigDraft::new();
            d.backend.mode = mode;
            let (shown, _) = visible(&d);
            for candidate in ["backend.archive", "backend.dicomweb", "backend.dimse"] {
                assert_eq!(
                    shown.contains(&candidate),
                    candidate == expected,
                    "mode {mode} should show only {expected}, but {candidate} was {:?}",
                    shown
                );
            }
        }
    }

    #[test]
    fn the_frontend_mode_decides_which_listeners_are_shown() {
        let mut d = ConfigDraft::new();

        d.frontend.mode = 0; // dimse
        let (shown, _) = visible(&d);
        assert!(shown.contains(&"frontend.dimse"));
        assert!(!shown.contains(&"frontend.dicomweb"));

        d.frontend.mode = 1; // dicom_web
        let (shown, _) = visible(&d);
        assert!(!shown.contains(&"frontend.dimse"));
        assert!(shown.contains(&"frontend.dicomweb"));

        d.frontend.mode = 2; // both
        let (shown, _) = visible(&d);
        assert!(shown.contains(&"frontend.dimse"));
        assert!(shown.contains(&"frontend.dicomweb"));
    }

    #[test]
    fn fhir_needs_the_archive_backend_and_its_own_switch() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 1; // dicom_web
        d.fhir.enabled = true;
        let (shown, _) = visible(&d);
        assert!(!shown.contains(&"frontend.fhir"), "FHIR requires the archive backend");

        d.backend.mode = 0;
        d.fhir.enabled = false;
        let (shown, fields) = visible(&d);
        assert!(shown.contains(&"frontend.fhir"), "the switch itself stays reachable");
        assert!(fields.contains(&"fhir.enabled"));
        assert!(!fields.contains(&"fhir.mode"), "nothing else until it is on");
        assert!(!fields.contains(&"fhir.endpoint"));
    }

    #[test]
    fn local_and_remote_fhir_show_different_fields() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 0;
        d.fhir.enabled = true;

        d.fhir.mode = 0; // local
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"fhir.path"));
        assert!(!fields.contains(&"fhir.endpoint"));

        d.fhir.mode = 1; // remote
        let (_, fields) = visible(&d);
        assert!(!fields.contains(&"fhir.path"));
        assert!(fields.contains(&"fhir.endpoint"));
        assert!(!fields.contains(&"fhir.client_id"), "OAuth is off");

        d.fhir.oauth_enabled = true;
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"fhir.client_id"));
        assert!(fields.contains(&"fhir.token_endpoint"));
    }

    #[test]
    fn backend_certificate_fields_wait_for_tls() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 1;
        d.dw_backend.use_tls = false;
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"dw_backend.endpoint"));
        assert!(!fields.contains(&"dw_backend.tls_ca_cert"));

        d.dw_backend.use_tls = true;
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"dw_backend.tls_ca_cert"));
    }

    #[test]
    fn c_move_fields_only_appear_for_c_move() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 2;

        d.dimse_client.retrieve_method = 0; // c_get
        let (_, fields) = visible(&d);
        assert!(!fields.contains(&"dimse_client.move_aet"));

        d.dimse_client.retrieve_method = 1; // c_move
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"dimse_client.move_aet"));
        assert!(fields.contains(&"dimse_client.move_port"));
    }

    #[test]
    fn the_signing_key_is_shown_only_when_auth_is_on() {
        let mut d = ConfigDraft::new();
        d.auth.enabled = false;
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"auth.enabled"));
        assert!(!fields.contains(&"auth.secret_key"));

        d.auth.enabled = true;
        let (_, fields) = visible(&d);
        assert!(fields.contains(&"auth.secret_key"));
    }

    /// A hidden field is still submitted, so `apply` must keep accepting every
    /// field regardless of what is on screen — otherwise switching modes would
    /// quietly discard the settings of the mode being left.
    #[test]
    fn hidden_fields_still_round_trip() {
        let mut d = ConfigDraft::new();
        d.backend.mode = 1;
        d.dw_backend.endpoint = "https://pacs.example.org".into();

        // The operator switches to the archive backend and saves. The DICOMWeb
        // fields are hidden but still posted.
        let mut form: HashMap<String, String> = values(&d);
        form.retain(|_, v| !v.is_empty());
        form.insert("backend.mode".to_string(), "0".to_string());

        let mut after = ConfigDraft::new();
        apply(&mut after, &form);
        assert_eq!(after.backend.mode, 0);
        assert_eq!(
            after.dw_backend.endpoint, "https://pacs.example.org",
            "the hidden section's settings survive"
        );
    }

    /// The rule strings the browser parses have to match what it expects.
    #[test]
    fn rules_encode_the_way_the_script_reads_them() {
        assert_eq!(encode(&[]), "");
        assert_eq!(encode(DIMSE_FRONTEND), "select:frontend.mode=0,2");
        assert_eq!(encode(AUTH_ON), "checked:auth.enabled");
        assert_eq!(
            encode(FHIR_OAUTH),
            "select:backend.mode=0;checked:fhir.enabled;select:fhir.mode=1;checked:fhir.oauth_enabled"
        );
    }
}

#[cfg(test)]
mod client_tests {
    use super::*;
    use dicom_gateway::config_edit::draft::ClientAuthEdit;

    /// Clients are managed on the Clients page. Rows posted to the
    /// configuration form — by a page from before that — must not replace the
    /// list, whose certificate fields this form does not carry.
    #[test]
    fn client_rows_posted_to_the_config_form_are_ignored() {
        let mut d = ConfigDraft::new();
        d.auth.clients.push(ClientAuthEdit {
            ae_title: "KEEP".into(),
            cert_serial: "0a".into(),
            ..Default::default()
        });
        let mut form = HashMap::new();
        form.insert("auth.client.listed".to_string(), "1".to_string());
        form.insert("auth.client.0.ae_title".to_string(), "OTHER".to_string());
        apply(&mut d, &form);
        assert_eq!(d.auth.clients.len(), 1);
        assert_eq!(d.auth.clients[0].cert_serial, "0a");
    }
}

#[cfg(test)]
mod pipeline_tests {
    use super::*;

    fn form(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn declared_parameters_are_read_by_their_kind() {
        let mut d = ConfigDraft::new();
        apply_pipelines(&mut d, &form(&[
            ("pipeline.listed", "1"),
            ("pipeline.0.ae_title", "FILL-IN"),
            ("pipeline.0.script", "pipelines/fill.rhai"),
            ("pipeline.0.files", ""),
            ("pipeline.0.declared", "1"),
            ("pipeline.0.param.int.settle_secs", "30"),
            ("pipeline.0.param.string.suffix", ""),
            ("pipeline.0.param.map.defaults", "InstitutionName = Example Hospital
AccessionNumber = NONE"),
            ("pipeline.0.param.list.aets", "A

B"),
            ("pipeline.0.bool.strict", "1"),
            ("pipeline.0.bool.verbose", "1"),
            ("pipeline.0.param.bool.verbose", "on"),
        ]));
        assert_eq!(d.pipelines.len(), 1);
        let p = d.pipelines[0].params_table().unwrap();
        assert_eq!(p["settle_secs"].as_integer(), Some(30));
        assert!(!p.contains_key("suffix"), "empty: the default applies");
        assert_eq!(p["defaults"]["InstitutionName"].as_str(), Some("Example Hospital"));
        assert_eq!(p["aets"].as_array().unwrap().len(), 2);
        assert_eq!(p["strict"].as_bool(), Some(false), "unticked");
        assert_eq!(p["verbose"].as_bool(), Some(true));
    }

    #[test]
    fn undeclared_parameters_are_taken_as_text_and_rows_can_go() {
        let mut d = ConfigDraft::new();
        apply_pipelines(&mut d, &form(&[
            ("pipeline.listed", "1"),
            ("pipeline.0.ae_title", "A"), ("pipeline.0.script", "a.rhai"), ("pipeline.0.params", "x = 1"),
            ("pipeline.1.ae_title", "B"), ("pipeline.1.script", "b.rhai"),
        ]));
        assert_eq!(d.pipelines.len(), 2);
        assert_eq!(d.pipelines[0].params, "x = 1");
        assert_eq!(d.pipelines[1].params, "");

        apply_pipelines(&mut d, &form(&[("csrf", "x")]));
        assert_eq!(d.pipelines.len(), 2, "a form without the list leaves it alone");
        apply_pipelines(&mut d, &form(&[("pipeline.listed", "1")]));
        assert!(d.pipelines.is_empty(), "the marker alone empties it");
    }
}

#[cfg(test)]
mod move_dest_tests {
    use super::*;

    fn row(i: usize, field: &str) -> String {
        format!("{MOVE_DEST_PREFIX}.{i}.{field}")
    }

    #[test]
    fn destination_rows_round_trip() {
        let mut form = HashMap::new();
        form.insert(list_marker(MOVE_DEST_PREFIX), "1".to_string());
        form.insert(row(0, "ae_title"), "WORKSTATION".to_string());
        form.insert(row(0, "host"), "10.0.0.5".to_string());
        form.insert(row(0, "port"), "11112".to_string());
        form.insert(row(0, "tls_ca_cert"), "/etc/gw/ca.pem".to_string());
        form.insert(row(0, "max_associations"), "3".to_string());
        form.insert(row(1, "ae_title"), "VIEWER".to_string());

        let mut d = ConfigDraft::new();
        apply(&mut d, &form);

        assert_eq!(d.move_destinations.len(), 2);
        let first = &d.move_destinations[0];
        assert_eq!(first.ae_title, "WORKSTATION");
        assert_eq!(first.host, "10.0.0.5");
        assert_eq!(first.port, "11112");
        assert_eq!(first.tls_ca_cert, "/etc/gw/ca.pem");
        assert_eq!(first.tls_client_key, "");
        assert_eq!(first.max_associations, "3");
        assert_eq!(d.move_destinations[1].ae_title, "VIEWER");
        assert_eq!(d.move_destinations[1].max_associations, "");
    }

    #[test]
    fn a_form_without_the_list_leaves_it_alone() {
        let mut d = ConfigDraft::new();
        d.move_destinations.push(MoveDestEdit { ae_title: "KEEP".into(), ..Default::default() });

        apply(&mut d, &HashMap::new());

        assert_eq!(d.move_destinations.len(), 1);
        assert_eq!(d.move_destinations[0].ae_title, "KEEP");
    }

    #[test]
    fn the_marker_alone_empties_the_list() {
        let mut d = ConfigDraft::new();
        d.move_destinations.push(MoveDestEdit { ae_title: "GONE".into(), ..Default::default() });

        let mut form = HashMap::new();
        form.insert(list_marker(MOVE_DEST_PREFIX), "1".to_string());
        apply(&mut d, &form);

        assert!(d.move_destinations.is_empty());
    }
}

#[cfg(test)]
mod caller_tests {
    use super::*;

    #[test]
    fn caller_rows_round_trip() {
        let mut form = HashMap::new();
        form.insert(list_marker(CALLER_PREFIX), "1".to_string());
        form.insert(format!("{CALLER_PREFIX}.0.aet"), "CT1".to_string());
        form.insert(format!("{CALLER_PREFIX}.0.ip"), "".to_string());
        form.insert(format!("{CALLER_PREFIX}.1.aet"), "".to_string());
        form.insert(format!("{CALLER_PREFIX}.1.ip"), "10.0.0.7".to_string());

        let mut d = ConfigDraft::new();
        apply(&mut d, &form);

        assert_eq!(d.archive.allowed_callers.len(), 2);
        assert_eq!(d.archive.allowed_callers[0].aet, "CT1");
        assert_eq!(d.archive.allowed_callers[0].ip, "");
        assert_eq!(d.archive.allowed_callers[1].ip, "10.0.0.7");
    }

    #[test]
    fn a_form_without_the_list_leaves_it_alone() {
        let mut d = ConfigDraft::new();
        d.archive.allowed_callers.push(AllowedCallerEdit { aet: "KEEP".into(), ip: String::new() });

        apply(&mut d, &HashMap::new());

        assert_eq!(d.archive.allowed_callers.len(), 1);
    }

    #[test]
    fn the_marker_alone_empties_the_list() {
        let mut d = ConfigDraft::new();
        d.archive.allowed_callers.push(AllowedCallerEdit { aet: "GONE".into(), ip: String::new() });

        let mut form = HashMap::new();
        form.insert(list_marker(CALLER_PREFIX), "1".to_string());
        apply(&mut d, &form);

        assert!(d.archive.allowed_callers.is_empty());
    }
}
