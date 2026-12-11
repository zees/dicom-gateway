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
//! A configuration being edited: every field as text, plus the round-trip
//! between that text and the file on disk.
//!
//! An editor cannot hold a [`Config`]. A port being typed passes through "80"
//! and "808" on its way to "8080", and a half-typed path is not a `PathBuf`;
//! rejecting those states would mean rejecting typing. So the draft is strings
//! and indices throughout, parsed only on the way out.
//!
//! Writing goes through `toml_edit` onto the document already on disk, so an
//! operator's comments, ordering and unrelated keys survive a save made from
//! the browser editor or the tray.
//!
//! [`Config`]: crate::config::Config

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use toml_edit::{value, Array, DocumentMut, Item, Table};

use crate::config::{
    self, BackendEncoding, BackendMode, Config, DicomWebService, DimseService, FhirMode,
    FrontendClientAuthMode, FrontendEncoding, FrontendMode, FrontendTlsVersionMode, RetrieveMethod,
};

use super::{
    compose_dicomweb_base_url, normalize_endpoint, set_optional_int, set_optional_str,
    split_dicomweb_base_url,
};

// ── Editable mirror structs (all Strings for text inputs) ─────────────────────

#[derive(Default)]
pub struct ScpEdit {
    pub ae_title: String,
    pub host: String,
    pub port: String,
    pub max_pdu: String,
    pub max_assoc: String,
    /// Empty string = key absent, i.e. derive a quarter of `max_assoc`; `0` disables the cap.
    pub max_assoc_per_peer: String,
    pub idle_timeout_secs: String,
    /// One UID per line (commas and spaces also separate); empty = key absent.
    pub extra_sop_classes: String,
    pub accept_unknown_sop_classes: bool,
    /// One UID per line, as for `extra_sop_classes`; empty = key absent.
    pub compressed_transfer_syntaxes: String,
    /// Parallel C-STORE associations per C-MOVE (`cmove_associations`).
    pub cmove_associations: String,
    pub services: ServiceSwitches,
}

#[derive(Default)]
pub struct FrontendEdit {
    pub mode: usize, // 0=dimse 1=dicomweb 2=both
    pub bind_addr: String,
    pub path: String,
    pub max_concurrent_requests: String,
    /// Empty string = key absent, i.e. derive a quarter of `max_concurrent_requests`;
    /// `0` disables the per-client cap.
    pub max_concurrent_requests_per_client: String,
    /// `public_url`; empty = key absent, BulkDataURIs built from the request.
    pub public_url: String,
    /// `cors_allowed_origins`, one origin per line; empty = no CORS.
    pub cors_allowed_origins: String,
    /// Index into [`FRONTEND_ENCODINGS`]; 0 = both, the default.
    pub encoding: usize,
    pub tls_version_mode: usize, // 0=tls13 1=tls13_fallback_tls12 2=tls12
    pub tls_dimse_enabled: bool,
    pub tls_dicomweb_enabled: bool,
    pub tls_cert: String,
    pub tls_key: String,
    pub tls_client_ca: String,
    /// `tls_crl`: CRLs checked for client certificates; empty = none.
    pub tls_crl: String,
    pub tls_client_auth_dimse: usize, // index into FRONTEND_CLIENT_AUTH_MODES
    pub tls_client_auth_dicomweb: usize,
    /// Services of the DICOMweb listener (`[frontend.dicomweb]`).
    pub services: ServiceSwitches,
}

#[derive(Default)]
pub struct FhirEdit {
    pub enabled: bool,
    pub mode: usize, // 0=local 1=remote
    // local mode
    pub path: String,
    /// Host (or host:port) entered by the user for the DICOMweb endpoint URL
    /// embedded in ImagingStudy.endpoint.  Scheme, port and path are derived.
    pub dicomweb_host: String,
    // remote mode
    pub endpoint: String,
    pub tls_ca_cert: String,
    pub tls_client_cert: String,
    pub tls_client_key: String,
    pub oauth_enabled: bool,
    pub token_endpoint: String,
    pub oauth_tls_ca_cert: String,
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Default)]
pub struct BackendEdit {
    pub mode: usize, // 0=archive 1=dicomweb 2=dimse
}

#[derive(Default)]
pub struct DicomWebBackendEdit {
    pub endpoint: String,
    pub path: String,
    pub use_tls: bool,
    pub tls_server_name: String,
    pub tls_ca_cert: String,
    pub tls_client_cert: String,
    pub tls_client_key: String,
    /// Fallback token for clients that cannot authenticate themselves. Empty = none.
    pub auth_token: String,
    /// Empty string = disabled; a number enables parallel retrieval above that threshold.
    pub parallel_retrieve_threshold: String,
    pub max_parallel_connections: String,
    pub acquire_timeout_secs: String,
    /// Index into [`BACKEND_ENCODINGS`]; 0 = binary, the default.
    pub encoding: usize,
    /// Used only with a binary server behind a frontend offering JSON.
    pub cache: RetrieveCacheEdit,
    pub services: ServiceSwitches,
}

/// The WADO-RS retrieve cache (`retrieve_cache*` of `[dimse_client]` and
/// `[dicomweb]`).
#[derive(Clone)]
pub struct RetrieveCacheEdit {
    pub retrieve_cache: bool,
    pub retrieve_cache_max_bytes: String,
    pub retrieve_cache_idle_secs: String,
    pub retrieve_cache_max_age_secs: String,
}

impl Default for RetrieveCacheEdit {
    fn default() -> Self {
        Self::of(&config::RetrieveCacheConfig::default())
    }
}

impl RetrieveCacheEdit {
    fn of(c: &config::RetrieveCacheConfig) -> Self {
        Self {
            retrieve_cache: c.retrieve_cache,
            retrieve_cache_max_bytes: c.retrieve_cache_max_bytes.to_string(),
            retrieve_cache_idle_secs: c.retrieve_cache_idle_secs.to_string(),
            retrieve_cache_max_age_secs: c.retrieve_cache_max_age_secs.to_string(),
        }
    }

    fn write(&self, t: &mut Table) {
        set_value(t, "retrieve_cache", self.retrieve_cache);
        for (key, text) in [
            ("retrieve_cache_max_bytes", &self.retrieve_cache_max_bytes),
            ("retrieve_cache_idle_secs", &self.retrieve_cache_idle_secs),
            ("retrieve_cache_max_age_secs", &self.retrieve_cache_max_age_secs),
        ] {
            set_optional_int(t, key, text);
        }
    }
}

#[derive(Default)]
pub struct ArchiveEdit {
    pub dir: String,
    pub accept_any_aet: bool,
    pub allowed_callers: Vec<AllowedCallerEdit>,
    pub allow_delete: bool,
    pub allow_patient_edit: bool,
    pub changes: bool,
    /// Entry count; empty or unparseable falls back to the default on save.
    pub changes_retain: String,
    /// Serve the archive browser on its own listener.
    pub browser: bool,
    pub browser_bind_addr: String,
}

#[derive(Default, Clone)]
pub struct AllowedCallerEdit {
    pub ip: String,
    pub aet: String,
}

#[derive(Default)]
pub struct DimseClientEdit {
    pub host: String,
    pub port: String,
    pub calling_aet: String,
    pub called_aet: String,
    pub max_connections: String,
    pub acquire_timeout_secs: String,
    /// Largest PDU accepted on an association the gateway opens, in bytes.
    pub max_pdu: String,
    /// Instances in a scope from which a retrieve is split over several C-GET
    /// associations; `0` keeps one.
    pub parallel_retrieve_threshold: String,
    /// C-GET associations one split retrieve may use.
    pub retrieve_associations: String,
    /// Seconds a C-FIND/C-ECHO association is kept for reuse; `0` keeps none.
    pub idle_association_secs: String,
    pub retrieve_method: usize, // 0=c_get 1=c_move
    pub move_aet: String,
    pub move_port: String,
    pub use_tls: bool,
    pub tls_server_name: String,
    pub tls_ca_cert: String,
    pub tls_client_cert: String,
    pub tls_client_key: String,
    /// Fallback token for clients that cannot authenticate themselves. Empty = none.
    pub auth_token: String,
    /// One UID per line, as for [`ScpEdit::extra_sop_classes`].
    pub extra_sop_classes: String,
    pub cache: RetrieveCacheEdit,
    pub services: ServiceSwitches,
}

#[derive(Default, Clone)]
pub struct MoveDestEdit {
    pub ae_title: String,
    pub host: String,
    pub port: String,
    pub tls_server_name: String,
    pub tls_ca_cert: String,
    pub tls_client_cert: String,
    pub tls_client_key: String,
    /// Parallel C-STORE associations; empty = key absent, i.e. `cmove_associations`.
    pub max_associations: String,
    /// STOW-RS URL for delivery over DICOMweb; empty = key absent.
    pub send_rs_url: String,
}

/// `t` as a table to insert, built fresh so that it is laid out where it is
/// inserted rather than where it was parsed.
fn toml_table(t: &toml::Table) -> Table {
    fn val(v: &toml::Value) -> toml_edit::Value {
        match v {
            toml::Value::String(s) => s.as_str().into(),
            toml::Value::Integer(i) => (*i).into(),
            toml::Value::Float(f) => (*f).into(),
            toml::Value::Boolean(b) => (*b).into(),
            toml::Value::Datetime(d) => d.to_string().into(),
            toml::Value::Array(a) => toml_edit::Value::Array(a.iter().map(val).collect()),
            toml::Value::Table(t) => {
                let mut inline = toml_edit::InlineTable::new();
                for (k, v) in t {
                    inline.insert(k, val(v));
                }
                toml_edit::Value::InlineTable(inline)
            }
        }
    }
    let mut out = Table::new();
    for (key, v) in t {
        match v {
            toml::Value::Table(sub) => { out.insert(key, Item::Table(toml_table(sub))); }
            other => { out.insert(key, Item::Value(val(other))); }
        }
    }
    out
}

/// One `[[frontend.scp.pipelines]]` entry (plan 33).
#[derive(Default, Clone)]
pub struct PipelineEdit {
    pub ae_title: String,
    pub script: String,
    /// Empty = key absent.
    pub files: String,
    /// The `params` table as TOML text. The browser editor fills it from the
    /// fields the script declares, or from a text box for a script that
    /// declares none; [`ConfigDraft::check`] refuses text that is not TOML.
    pub params: String,
}

impl PipelineEdit {
    pub fn params_table(&self) -> Result<toml::Table> {
        toml::from_str(&self.params).context("params are not valid TOML")
    }
}

/// The browser administration UI.
///
/// Accounts are deliberately absent: a password belongs in
/// `dicom-gateway admin passwd`, which hashes it, rather than in a text field
/// that would invite putting a plaintext one in the file.
#[derive(Default)]
pub struct AdminEdit {
    pub enabled: bool,
    pub bind_addr: String,
    pub tls_cert: String,
    pub tls_key: String,
    /// `tls_client_ca`: the operators' CA, kept apart from the frontend's once
    /// that trusts the gateway CA. Empty = key absent.
    pub tls_client_ca: String,
    /// `require_client_cert`. Read-only, like `accounts`.
    pub require_client_cert: bool,
    /// How many `[[admin.users]]` the file carries. Read-only: never written
    /// back, but whether there are any decides whether the listener starts, so
    /// an editor needs it to warn accurately.
    pub accounts: usize,
    /// `allow_network_without_login`. Read-only like `accounts`, and for the
    /// same reason: it decides whether the listener starts. A save leaves the
    /// key in the file untouched.
    pub allow_network_without_login: bool,
    /// `allow_network_without_tls`. Read-only, as above.
    pub allow_network_without_tls: bool,
}

/// Which services of one DIMSE or DICOMweb interface are switched on.
///
/// Held as the file's `disabled_services` list, by identifier, like
/// [`PerformanceEdit`]: every service is on unless named.
#[derive(Default)]
pub struct ServiceSwitches {
    pub disabled: Vec<String>,
}

impl ServiceSwitches {
    fn of<T: Copy>(disabled: &[T], id: fn(T) -> &'static str) -> Self {
        Self { disabled: disabled.iter().map(|s| id(*s).to_string()).collect() }
    }

    pub fn is_enabled(&self, id: &str) -> bool {
        !self.disabled.iter().any(|d| d.trim() == id)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        if enabled {
            self.disabled.retain(|d| d.trim() != id);
        } else if self.is_enabled(id) {
            self.disabled.push(id.to_string());
        }
    }

    /// Write `disabled_services`, or remove the key while everything is on.
    fn write(&self, table: &mut Table) {
        if self.disabled.is_empty() {
            table.remove("disabled_services");
        } else {
            set_value(table, "disabled_services", Array::from_iter(self.disabled.iter().map(|d| d.trim())));
        }
    }
}

/// `[render]`: whether pixel data is rendered for viewing (plan 36).
pub struct RenderEdit {
    pub enabled: bool,
}

impl Default for RenderEdit {
    fn default() -> Self {
        Self { enabled: true }
    }
}

/// Which operation kinds the admin UI's Performance tab records.
///
/// Held as the file's exclusion list rather than a flag per kind, so an id this
/// editor does not know — written by a newer gateway, say — survives a save.
#[derive(Default)]
pub struct PerformanceEdit {
    pub exclude: Vec<String>,
}

impl PerformanceEdit {
    pub fn is_recorded(&self, id: &str) -> bool {
        !self.exclude.iter().any(|e| e.trim() == id)
    }

    pub fn set_recorded(&mut self, id: &str, recorded: bool) {
        if recorded {
            self.exclude.retain(|e| e.trim() != id);
        } else if self.is_recorded(id) {
            self.exclude.push(id.to_string());
        }
    }
}

#[derive(Default)]
pub struct LogEdit {
    pub level: usize, // 0=trace 1=debug 2=info 3=warn 4=error
    pub file: bool,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ClientAuthEdit {
    pub ae_title: String,
    pub description: String,
    pub token_hash: String,
    /// The certificate the gateway CA issued, when it did: serial and SHA-256
    /// in hex, expiry in RFC 3339. Empty = key absent.
    pub cert_serial: String,
    pub cert_fingerprint: String,
    pub cert_not_after: String,
    /// When the client was onboarded, RFC 3339; empty = key absent.
    pub created: String,
}

pub struct AuthEdit {
    pub enabled: bool,
    pub mode: usize, // 0=local 1=remote (remote not yet implemented)
    pub secret_key: String,
    pub clients: Vec<ClientAuthEdit>,
    /// `bind_identity`; written only when switched off, the default being on.
    pub bind_identity: bool,
}

impl Default for AuthEdit {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: 0,
            secret_key: String::new(),
            clients: Vec::new(),
            bind_identity: true,
        }
    }
}

/// `[atna]`, `[atna.repository]` and `[atna.audit]`: the audit trail.
///
/// Switching a part off writes `enabled = false` into its table rather than
/// removing it, so its other settings survive for switching it on again.
pub struct AtnaEdit {
    /// `[atna] enforce`; written only when on.
    pub enforce: bool,
    pub audit_source_id: String,
    pub enterprise_site_id: String,
    /// `[atna.repository]` is present and enabled.
    pub repository: bool,
    /// Blank = key absent, `audit/<instance>.db`.
    pub repository_db: String,
    pub retain_days: String,
    /// `[atna.repository] listen_tls` / `listen_udp`; blank = key absent,
    /// not listening (plan 44 part B).
    pub listen_tls: String,
    pub listen_udp: String,
    /// `[atna.repository] allowed_networks`, comma separated.
    pub allowed_networks: String,
    /// `[atna.audit]` is present and enabled.
    pub sender: bool,
    pub host: String,
    /// Blank = key absent, the transport's default port.
    pub port: String,
    /// Index into [`AUDIT_TRANSPORTS`].
    pub transport: usize,
    pub tls_ca_cert: String,
    pub tls_client_cert: String,
    pub tls_client_key: String,
    pub spool_max_bytes: String,
}

impl Default for AtnaEdit {
    fn default() -> Self {
        Self {
            enforce: false,
            audit_source_id: String::new(),
            enterprise_site_id: String::new(),
            repository: false,
            repository_db: String::new(),
            retain_days: "2190".into(),
            listen_tls: String::new(),
            listen_udp: String::new(),
            allowed_networks: String::new(),
            sender: false,
            host: String::new(),
            port: String::new(),
            transport: 0,
            tls_ca_cert: String::new(),
            tls_client_cert: String::new(),
            tls_client_key: String::new(),
            spool_max_bytes: (100u64 * 1024 * 1024).to_string(),
        }
    }
}

/// `[atna.audit] transport`, in the order of the select.
pub const AUDIT_TRANSPORTS: &[&str] = &["tls", "udp"];

pub const FHIR_MODES: &[&str] = &["local", "remote"];
pub const AUTH_MODES: &[&str] = &["local", "remote"];
pub const FRONTEND_MODES: &[&str] = &["dimse", "dicom_web", "both"];
pub const FRONTEND_TLS_VERSION_MODE_LABELS: &[&str] = &[
    "TLS 1.3",
    "TLS 1.3 with fallback 1.2",
    "TLS 1.2",
];
pub const FRONTEND_CLIENT_AUTH_MODES: &[&str] = &["off", "optional", "required"];
pub const BACKEND_MODES: &[&str] = &["archive", "dicom_web", "dimse"];
pub const RETRIEVE_METHODS: &[&str] = &["c_get", "c_move"];
/// `[frontend.dicomweb] encoding`, in the order of [`FrontendEncoding::ALL`].
pub const FRONTEND_ENCODINGS: &[&str] = &["both", "binary", "json"];
/// `[dicomweb] encoding`, in the order of [`BackendEncoding::ALL`].
pub const BACKEND_ENCODINGS: &[&str] = &["binary", "json"];
pub const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];



/// Set a key's value while keeping the decoration around it.
///
/// `table["k"] = value(v)` replaces the whole item, and the item owns the
/// spacing and any trailing `# comment` on that line. An editor that rewrites
/// every key on every save would therefore strip an operator's annotations the
/// first time they pressed Save — which is the opposite of why writes go
/// through `toml_edit` at all.
/// Write a UID list typed as free text, or remove the key when it holds none.
fn set_uid_list(table: &mut Table, key: &str, text: &str) {
    let uids: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    if uids.is_empty() {
        table.remove(key);
    } else {
        set_value(table, key, Array::from_iter(uids));
    }
}

/// The default list is written as no key, so the file follows the default as
/// syntaxes are added to it; an empty list as `[]`, which turns them all off.
fn set_compressed_transfer_syntaxes(table: &mut Table, text: &str) {
    const KEY: &str = "compressed_transfer_syntaxes";
    let uids: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .collect();
    if uids == crate::config::ALLOWED_COMPRESSED_TRANSFER_SYNTAXES {
        table.remove(KEY);
    } else {
        set_value(table, KEY, Array::from_iter(uids));
    }
}

fn set_value(table: &mut Table, key: &str, v: impl Into<toml_edit::Value>) {
    let decor = table
        .get(key)
        .and_then(Item::as_value)
        .map(|existing| existing.decor().clone());

    table[key] = value(v);

    if let Some(decor) = decor
        && let Some(written) = table.get_mut(key).and_then(Item::as_value_mut)
    {
        *written.decor_mut() = decor;
    }
}


/// Everything an editor holds about one configuration file.
#[derive(Default)]
pub struct ConfigDraft {
    /// Top-level `name`; blank writes no key.
    pub name: String,
    pub scp: ScpEdit,
    pub frontend: FrontendEdit,
    pub fhir: FhirEdit,
    pub backend: BackendEdit,
    pub dw_backend: DicomWebBackendEdit,
    pub archive: ArchiveEdit,
    pub dimse_client: DimseClientEdit,
    pub move_destinations: Vec<MoveDestEdit>,
    pub pipelines: Vec<PipelineEdit>,
    pub log: LogEdit,
    pub auth: AuthEdit,
    pub admin: AdminEdit,
    pub performance: PerformanceEdit,
    pub render: RenderEdit,
    pub atna: AtnaEdit,
}

impl ConfigDraft {
    /// A draft carrying the defaults an editor should start from.
    ///
    /// Not `Default`: the useful starting point is not every field empty but
    /// the values the gateway would itself assume.
    pub fn new() -> Self {
        Self {
            fhir: FhirEdit {
                path: "/fhir".into(),
                dicomweb_host: "localhost".into(),
                ..Default::default()
            },
            archive: ArchiveEdit {
                accept_any_aet: true,
                allow_delete: true,
                changes: true,
                changes_retain: "100000".to_string(),
                browser_bind_addr: config::default_browser_bind_addr(),
                ..Default::default()
            },
            dimse_client: DimseClientEdit {
                max_connections: "10".into(),
                acquire_timeout_secs: "300".into(),
                max_pdu: "262144".into(),
                parallel_retrieve_threshold: "50".into(),
                retrieve_associations: "4".into(),
                idle_association_secs: "20".into(),
                ..Default::default()
            },
            log: LogEdit { level: 2, ..Default::default() },
            admin: AdminEdit {
                bind_addr: "127.0.0.1:8443".into(),
                ..Default::default()
            },
            performance: PerformanceEdit {
                exclude: config::PerformanceConfig::default().exclude,
            },
            // Empty would be written as `[]`, turning the default off.
            scp: ScpEdit {
                compressed_transfer_syntaxes: config::default_compressed_transfer_syntaxes().join("\n"),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Read a configuration file into a draft.
    ///
    /// Parsed but not validated: the file an operator most needs to open in an
    /// editor is the one the gateway refuses to start with, so a refusal must
    /// not stand between them and the field that caused it.
    /// [`Self::check`] is what keeps a bad value from being written back.
    pub fn read(path: &Path) -> Result<Self> {
        let cfg = config::parse_file(path)?;
        let mut draft = Self::new();
        draft.from_config(&cfg);
        // The default database, filled in by `resolve_paths`, stays unwritten.
        let mut defaults: Config = toml::from_str("[atna.repository]").expect("a valid table");
        config::resolve_paths(&mut defaults, path);
        let default_db = defaults.atna.repository.and_then(|r| r.db).map(|p| p.display().to_string());
        if default_db.as_deref() == Some(draft.atna.repository_db.as_str()) {
            draft.atna.repository_db.clear();
        }
        Ok(draft)
    }

    /// Fill this draft from a loaded configuration.
    pub fn from_config(&mut self, cfg: &Config) {
        self.name = cfg.name.clone().unwrap_or_default();

        // SCP (nested under frontend)
        self.scp.ae_title = cfg.frontend.scp.ae_title.clone();
        self.scp.host = cfg.frontend.scp.host.clone();
        self.scp.port = cfg.frontend.scp.port.to_string();
        self.scp.max_pdu = cfg.frontend.scp.max_pdu_length.to_string();
        self.scp.max_assoc = cfg.frontend.scp.max_associations.to_string();
        self.scp.max_assoc_per_peer = cfg.frontend.scp.max_associations_per_peer
            .map(|n| n.to_string()).unwrap_or_default();
        self.scp.idle_timeout_secs = cfg.frontend.scp.idle_timeout_secs.to_string();
        self.scp.extra_sop_classes = cfg.frontend.scp.extra_sop_classes.join("\n");
        self.scp.accept_unknown_sop_classes = cfg.frontend.scp.accept_unknown_sop_classes;
        self.scp.compressed_transfer_syntaxes = cfg.frontend.scp.compressed_transfer_syntaxes.join("\n");
        self.scp.cmove_associations = cfg.frontend.scp.cmove_associations.to_string();
        self.scp.services = ServiceSwitches::of(&cfg.frontend.scp.disabled_services, DimseService::id);
        self.pipelines = cfg.frontend.scp.pipelines.iter().map(|p| PipelineEdit {
            ae_title: p.ae_title.clone(),
            script: p.script.display().to_string(),
            files: p.files.as_ref().map(|f| f.display().to_string()).unwrap_or_default(),
            params: toml::to_string(&p.params).unwrap_or_default(),
        }).collect();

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
        self.dw_backend.encoding = cfg.dicomweb.as_ref()
            .and_then(|c| BackendEncoding::ALL.iter().position(|e| *e == c.encoding))
            .unwrap_or(0);
        self.dw_backend.cache = cfg.dicomweb.as_ref()
            .map(|c| RetrieveCacheEdit::of(&c.cache))
            .unwrap_or_default();
        self.dw_backend.services = cfg.dicomweb.as_ref()
            .map(|c| ServiceSwitches::of(&c.disabled_services, DicomWebService::id))
            .unwrap_or_default();

        // Archive backend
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

        // DIMSE client backend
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

        // Move destinations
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

        // Log
        self.log.level = LOG_LEVELS.iter().position(|&l| l == cfg.log.level.as_str()).unwrap_or(2);
        self.log.file = cfg.log.file;

        // Admin UI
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

        // Performance recording
        self.performance.exclude = cfg.performance.exclude.clone();

        // Rendering
        self.render.enabled = cfg.render.enabled;

        // Audit trail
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

        // Auth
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


    /// Apply this draft onto a parsed document, preserving everything in it
    /// that the draft does not own.
    ///
    /// Takes `&mut self` because enabling authentication without a signing key
    /// mints one, and the draft has to keep it — the editor must show the
    /// operator the key it just wrote to their file.
    pub fn apply(&mut self, doc: &mut DocumentMut) {
        // Remove legacy top-level [scp] if present
        doc.remove("scp");

        // Top-level keys render ahead of every table, which is where TOML
        // needs `name` to be for it not to land in the table above it.
        match self.name.trim() {
            "" => { doc.remove("name"); }
            name => set_value(doc.as_table_mut(), "name", name),
        }

        // [frontend]
        {
            let fe = doc["frontend"].or_insert(Item::Table(Table::new()));
            let t = fe.as_table_mut().unwrap();
            set_value(t, "mode", FRONTEND_MODES[self.frontend.mode]);

            // [frontend.scp]
            {
                let scp = t["scp"].or_insert(Item::Table(Table::new()));
                let st = scp.as_table_mut().unwrap();
                set_value(st, "ae_title", self.scp.ae_title.trim());
                set_value(st, "host", self.scp.host.trim());
                if let Ok(p) = self.scp.port.trim().parse::<i64>() { st["port"] = value(p); }
                if let Ok(p) = self.scp.max_pdu.trim().parse::<i64>() { st["max_pdu_length"] = value(p); }
                if let Ok(p) = self.scp.max_assoc.trim().parse::<i64>() { st["max_associations"] = value(p); }
                // Blank means "let the gateway derive it" — write no key at all,
                // so the file keeps tracking `max_associations` instead of
                // pinning whatever the derived value happened to be today.
                set_optional_int(st, "max_associations_per_peer", &self.scp.max_assoc_per_peer);
                if let Ok(p) = self.scp.idle_timeout_secs.trim().parse::<i64>() {
                    set_value(st, "idle_timeout_secs", p);
                }
                set_uid_list(st, "extra_sop_classes", &self.scp.extra_sop_classes);
                // Omitted when off, so existing configs stay untouched.
                if self.scp.accept_unknown_sop_classes {
                    set_value(st, "accept_unknown_sop_classes", true);
                } else {
                    st.remove("accept_unknown_sop_classes");
                }
                set_compressed_transfer_syntaxes(st, &self.scp.compressed_transfer_syntaxes);
                if let Ok(n) = self.scp.cmove_associations.trim().parse::<i64>() {
                    set_value(st, "cmove_associations", n);
                }
                self.scp.services.write(st);

                // [[frontend.scp.pipelines]]
                if self.pipelines.is_empty() {
                    st.remove("pipelines");
                } else {
                    let mut arr = toml_edit::ArrayOfTables::new();
                    for pipeline in &self.pipelines {
                        let mut t = Table::new();
                        set_value(&mut t, "ae_title", pipeline.ae_title.trim());
                        set_value(&mut t, "script", pipeline.script.trim());
                        if !pipeline.files.trim().is_empty() {
                            set_value(&mut t, "files", pipeline.files.trim());
                        }
                        // Text that is not TOML is left out here; `check`
                        // refuses it before anything is written.
                        if let Ok(params) = pipeline.params_table()
                            && !params.is_empty()
                        {
                            // Implicit: a header only when it holds values of
                            // its own, not before `[…params.defaults]` alone.
                            let mut params = toml_table(&params);
                            params.set_implicit(true);
                            t.insert("params", Item::Table(params));
                        }
                        arr.push(t);
                    }
                    st.insert("pipelines", Item::ArrayOfTables(arr));
                }
            }

            let has_dw = self.frontend.mode == 1 || self.frontend.mode == 2;
            if has_dw {
                let dw = t["dicomweb"].or_insert(Item::Table(Table::new()));
                let dt = dw.as_table_mut().unwrap();
                set_value(dt, "bind_addr", self.frontend.bind_addr.trim());
                let dicomweb_path = {
                    let trimmed = self.frontend.path.trim();
                    if trimmed.is_empty() { "/dicomweb" } else { trimmed }
                };
                set_value(dt, "path", dicomweb_path);
                if let Ok(n) = self.frontend.max_concurrent_requests.trim().parse::<i64>() {
                    set_value(dt, "max_concurrent_requests", n);
                }
                set_optional_int(
                    dt,
                    "max_concurrent_requests_per_client",
                    &self.frontend.max_concurrent_requests_per_client,
                );
                set_optional_str(dt, "public_url", &self.frontend.public_url);
                set_uid_list(dt, "cors_allowed_origins", &self.frontend.cors_allowed_origins);
                match FRONTEND_ENCODINGS.get(self.frontend.encoding) {
                    Some(&encoding) if self.frontend.encoding > 0 => set_value(dt, "encoding", encoding),
                    _ => { dt.remove("encoding"); }
                }
                self.frontend.services.write(dt);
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
            set_value(t, "tls_dimse_enabled", self.frontend.tls_dimse_enabled);
            set_value(t, "tls_dicomweb_enabled", self.frontend.tls_dicomweb_enabled);
            set_optional_str(t, "tls_client_ca", &self.frontend.tls_client_ca);
            set_optional_str(t, "tls_crl", &self.frontend.tls_crl);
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
            set_value(t, "mode", BACKEND_MODES[self.backend.mode]);
        }

        // [dicomweb] (backend)
        match self.backend.mode {
            1 => {
                let dw = doc["dicomweb"].or_insert(Item::Table(Table::new()));
                let t = dw.as_table_mut().unwrap();
                let normalized_endpoint = match normalize_endpoint(&self.dw_backend.endpoint, self.dw_backend.use_tls) {
                    Ok(v) => v,
                    Err(_) => self.dw_backend.endpoint.trim().to_string(),
                };
                let base_url = compose_dicomweb_base_url(&normalized_endpoint, &self.dw_backend.path);
                set_value(t, "base_url", base_url);
                set_value(t, "use_tls", self.dw_backend.use_tls);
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
                    set_value(t, "parallel_retrieve_threshold", n);
                    if let Ok(m) = self.dw_backend.max_parallel_connections.trim().parse::<i64>() {
                        set_value(t, "max_parallel_connections", m);
                    } else {
                        t.remove("max_parallel_connections");
                    }
                    if let Ok(s) = self.dw_backend.acquire_timeout_secs.trim().parse::<i64>() {
                        set_value(t, "acquire_timeout_secs", s);
                    } else {
                        t.remove("acquire_timeout_secs");
                    }
                } else {
                    t.remove("parallel_retrieve_threshold");
                    t.remove("max_parallel_connections");
                    t.remove("acquire_timeout_secs");
                }
                match BACKEND_ENCODINGS.get(self.dw_backend.encoding) {
                    Some(&encoding) if self.dw_backend.encoding > 0 => set_value(t, "encoding", encoding),
                    _ => { t.remove("encoding"); }
                }
                self.dw_backend.cache.write(t);
                self.dw_backend.services.write(t);
            }
            _ => { doc.remove("dicomweb"); }
        }

        // [archive]
        match self.backend.mode {
            0 => {
                let arc = doc["archive"].or_insert(Item::Table(Table::new()));
                let t = arc.as_table_mut().unwrap();
                set_value(t, "dir", self.archive.dir.trim());
                set_value(t, "accept_any_aet", self.archive.accept_any_aet);
                set_value(t, "allow_delete", self.archive.allow_delete);
                set_value(t, "allow_patient_edit", self.archive.allow_patient_edit);
                set_value(t, "changes", self.archive.changes);
                t["changes_retain"] =
                    value(self.archive.changes_retain.trim().parse::<i64>().unwrap_or(100_000));
                set_value(t, "browser", self.archive.browser);
                set_value(t, "browser_bind_addr", self.archive.browser_bind_addr.trim());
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
                set_value(t, "host", self.dimse_client.host.trim());
                if let Ok(p) = self.dimse_client.port.trim().parse::<i64>() { t["port"] = value(p); }
                set_value(t, "calling_ae_title", self.dimse_client.calling_aet.trim());
                set_value(t, "called_ae_title", self.dimse_client.called_aet.trim());
                if let Ok(p) = self.dimse_client.max_connections.trim().parse::<i64>() { t["max_connections"] = value(p); }
                if let Ok(s) = self.dimse_client.acquire_timeout_secs.trim().parse::<i64>() {
                    set_value(t, "acquire_timeout_secs", s);
                }
                if let Ok(p) = self.dimse_client.max_pdu.trim().parse::<i64>() {
                    set_value(t, "max_pdu_length", p);
                }
                if let Ok(n) = self.dimse_client.parallel_retrieve_threshold.trim().parse::<i64>() {
                    set_value(t, "parallel_retrieve_threshold", n);
                }
                if let Ok(n) = self.dimse_client.retrieve_associations.trim().parse::<i64>() {
                    set_value(t, "retrieve_associations", n);
                }
                if let Ok(n) = self.dimse_client.idle_association_secs.trim().parse::<i64>() {
                    set_value(t, "idle_association_secs", n);
                }
                set_value(t, "retrieve_method", RETRIEVE_METHODS[self.dimse_client.retrieve_method]);
                set_value(t, "use_tls", self.dimse_client.use_tls);
                set_optional_str(t, "move_aet", &self.dimse_client.move_aet);
                if let Ok(p) = self.dimse_client.move_port.trim().parse::<i64>() {
                    set_value(t, "move_port", p);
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
                set_uid_list(t, "extra_sop_classes", &self.dimse_client.extra_sop_classes);
                self.dimse_client.cache.write(t);
                self.dimse_client.services.write(t);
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
                set_value(&mut t, "ae_title", dest.ae_title.trim());
                set_value(&mut t, "host", dest.host.trim());
                if let Ok(p) = dest.port.trim().parse::<i64>() { t["port"] = value(p); }
                set_optional_str(&mut t, "tls_server_name", &dest.tls_server_name);
                set_optional_str(&mut t, "tls_ca_cert", &dest.tls_ca_cert);
                set_optional_str(&mut t, "tls_client_cert", &dest.tls_client_cert);
                set_optional_str(&mut t, "tls_client_key", &dest.tls_client_key);
                set_optional_int(&mut t, "max_associations", &dest.max_associations);
                set_optional_str(&mut t, "send_rs_url", &dest.send_rs_url);
                arr.push(t);
            }
            doc["move_destinations"] = Item::ArrayOfTables(arr);
        }

        // [log]
        {
            let log = doc["log"].or_insert(Item::Table(Table::new()));
            let t = log.as_table_mut().unwrap();
            set_value(t, "level", LOG_LEVELS[self.log.level]);
            set_value(t, "file", self.log.file);
        }

        // [admin]
        //
        // Only touched when it is switched on or the file already carries the
        // table. Writing it unconditionally would sprinkle an `[admin]` section
        // into every configuration that has never wanted one — while a file
        // that *does* have the table must still be able to record
        // `enabled = false`, so the presence check cannot be on the flag alone.
        if self.admin.enabled
            || doc.get("admin").is_some()
            || !self.admin.tls_client_ca.trim().is_empty()
        {
            let admin = doc["admin"].or_insert(Item::Table(Table::new()));
            let t = admin.as_table_mut().unwrap();
            set_value(t, "enabled", self.admin.enabled);
            set_value(t, "bind_addr", self.admin.bind_addr.trim());
            set_optional_str(t, "tls_cert", &self.admin.tls_cert);
            set_optional_str(t, "tls_key", &self.admin.tls_key);
            set_optional_str(t, "tls_client_ca", &self.admin.tls_client_ca);
        }

        // [performance]
        //
        // The [admin] rule again: a file without the table that still holds the
        // default gets none, while a file carrying it can record any list —
        // including the empty one that switches the default exclusion off.
        if self.performance.exclude != config::PerformanceConfig::default().exclude
            || doc.get("performance").is_some()
        {
            let performance = doc["performance"].or_insert(Item::Table(Table::new()));
            let t = performance.as_table_mut().unwrap();
            set_value(t, "exclude", Array::from_iter(self.performance.exclude.iter().map(|e| e.trim())));
        }

        // [render]
        //
        // Only `enabled = false` is written: the default is on, so a section
        // holding only defaults is left out, and `max_decoded_bytes`, which
        // the editor does not show, is kept as the file has it.
        if self.render.enabled {
            if let Some(t) = doc.get_mut("render").and_then(Item::as_table_mut) {
                t.remove("enabled");
                if t.is_empty() {
                    doc.remove("render");
                }
            }
        } else {
            let render = doc["render"].or_insert(Item::Table(Table::new()));
            set_value(render.as_table_mut().unwrap(), "enabled", false);
        }

        // [atna], [atna.repository], [atna.audit]
        //
        // The [admin] rule: nothing is added to a file that has never audited,
        // and a part switched off keeps its table with `enabled = false`.
        let a = &self.atna;
        if a.enforce || a.repository || a.sender || !a.audit_source_id.trim().is_empty()
            || !a.enterprise_site_id.trim().is_empty() || doc.get("atna").is_some()
        {
            let atna = doc["atna"].or_insert(Item::Table(Table::new()));
            let t = atna.as_table_mut().unwrap();
            if a.enforce {
                set_value(t, "enforce", true);
            } else {
                t.remove("enforce");
            }
            set_optional_str(t, "audit_source_id", &a.audit_source_id);
            set_optional_str(t, "enterprise_site_id", &a.enterprise_site_id);

            if a.repository || t.get("repository").is_some() {
                let repo = t["repository"].or_insert(Item::Table(Table::new()));
                let rt = repo.as_table_mut().unwrap();
                if a.repository {
                    rt.remove("enabled");
                    set_optional_str(rt, "db", &a.repository_db);
                    if let Ok(days) = a.retain_days.trim().parse::<i64>() {
                        set_value(rt, "retain_days", days);
                    }
                    set_optional_str(rt, "listen_tls", &a.listen_tls);
                    set_optional_str(rt, "listen_udp", &a.listen_udp);
                    let networks: Vec<&str> =
                        a.allowed_networks.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
                    if networks.is_empty() {
                        rt.remove("allowed_networks");
                    } else {
                        set_value(rt, "allowed_networks", Array::from_iter(networks));
                    }
                } else {
                    set_value(rt, "enabled", false);
                }
            }

            if a.sender || t.get("audit").is_some() {
                let audit = t["audit"].or_insert(Item::Table(Table::new()));
                let st = audit.as_table_mut().unwrap();
                if a.sender {
                    st.remove("enabled");
                    set_value(st, "host", a.host.trim());
                    set_optional_int(st, "port", &a.port);
                    match AUDIT_TRANSPORTS.get(a.transport) {
                        Some(&transport) if a.transport > 0 => set_value(st, "transport", transport),
                        _ => { st.remove("transport"); }
                    }
                    set_optional_str(st, "tls_ca_cert", &a.tls_ca_cert);
                    set_optional_str(st, "tls_client_cert", &a.tls_client_cert);
                    set_optional_str(st, "tls_client_key", &a.tls_client_key);
                    if let Ok(bytes) = a.spool_max_bytes.trim().parse::<i64>() {
                        set_value(st, "spool_max_bytes", bytes);
                    }
                } else {
                    set_value(st, "enabled", false);
                }
            }
        }

        // [auth] + [[auth.clients]]
        if self.auth.enabled {
            if self.auth.secret_key.trim().is_empty() {
                self.auth.secret_key = crate::auth::generate_secret_key();
            }
            let auth = doc["auth"].or_insert(Item::Table(Table::new()));
            let t = auth.as_table_mut().unwrap();
            set_value(t, "secret_key", self.auth.secret_key.trim());
            if self.auth.bind_identity {
                t.remove("bind_identity");
            } else {
                set_value(t, "bind_identity", false);
            }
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
                    for (key, text) in [
                        ("cert_serial", &c.cert_serial),
                        ("cert_fingerprint", &c.cert_fingerprint),
                        ("cert_not_after", &c.cert_not_after),
                        ("created", &c.created),
                    ] {
                        if !text.trim().is_empty() {
                            inner.insert(key, text.trim().into());
                        }
                    }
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
            set_value(t, "mode", FHIR_MODES[self.fhir.mode]);
            match self.fhir.mode {
                0 => {
                    // local
                    let fhir_path = self.fhir.path.trim();
                    set_value(t, "path", if fhir_path.is_empty() { "/fhir" } else { fhir_path });
                    let scheme = if self.frontend.tls_dicomweb_enabled { "https" } else { "http" };
                    let port = self.frontend.bind_addr.trim().rsplit(':').next().unwrap_or("8080");
                    let dw_path = { let p = self.frontend.path.trim(); if p.is_empty() { "/dicomweb" } else { p } };
                    let host = { let h = self.fhir.dicomweb_host.trim(); if h.is_empty() { "localhost" } else { h } };
                    set_value(t, "dicomweb_endpoint_url", format!("{scheme}://{host}:{port}{dw_path}"));
                    t.remove("endpoint");
                    t.remove("oauth");
                }
                _ => {
                    // remote
                    set_value(t, "endpoint", self.fhir.endpoint.trim());
                    t.remove("path");
                    t.remove("dicomweb_endpoint_url");
                    set_optional_str(t, "tls_ca_cert", &self.fhir.tls_ca_cert);
                    set_optional_str(t, "tls_client_cert", &self.fhir.tls_client_cert);
                    set_optional_str(t, "tls_client_key", &self.fhir.tls_client_key);
                    if self.fhir.oauth_enabled {
                        let oauth = t["oauth"].or_insert(Item::Table(Table::new()));
                        let ot = oauth.as_table_mut().unwrap();
                        set_value(ot, "token_endpoint", self.fhir.token_endpoint.trim());
                        set_value(ot, "client_id", self.fhir.client_id.trim());
                        set_value(ot, "client_secret", self.fhir.client_secret.trim());
                        set_optional_str(ot, "tls_ca_cert", &self.fhir.oauth_tls_ca_cert);
                    } else {
                        t.remove("oauth");
                    }
                }
            }
        } else {
            doc.remove("fhir");
        }

    }

    /// This draft applied to the file at `path`, as TOML text.
    ///
    /// Does not write anything: a caller that is about to restart a service
    /// around the result wants to check it first.
    pub fn rendered(&mut self, path: &Path) -> Result<String> {
        let original = std::fs::read_to_string(path)
            .with_context(|| format!("Cannot read {}", path.display()))?;
        let mut doc: DocumentMut = original
            .parse()
            .with_context(|| format!("Cannot parse {}", path.display()))?;
        self.apply(&mut doc);
        Ok(doc.to_string())
    }

    /// Check that what this draft would write is a configuration the gateway
    /// will actually start with.
    ///
    /// The browser editor restarts the instance around the file it just wrote,
    /// and an instance that cannot start serves no page to fix itself from —
    /// so the check happens before the write, not after.
    pub fn check(&mut self, path: &Path) -> Result<()> {
        for pipeline in &self.pipelines {
            pipeline.params_table().with_context(|| format!("pipeline {}", pipeline.ae_title.trim()))?;
        }
        let text = self.rendered(path)?;
        let mut cfg: Config = toml::from_str(&text).context("The result is not a valid configuration")?;
        config::resolve_paths(&mut cfg, path);
        config::validate(&cfg)
    }

    /// [`Self::check`], then [`Self::write`].
    pub fn write_checked(&mut self, path: &Path) -> Result<()> {
        self.check(path)?;
        self.write(path)
    }

    /// Write this draft back to `path`, preserving the file's comments.
    ///
    /// The previous contents are copied to `<path>.bak` first. A save that
    /// produces an unstartable instance is the one case where the operator
    /// most needs the old file, and the browser editor cannot offer them an
    /// "undo" once the service has restarted around it.
    ///
    /// The file is rewritten in place, not replaced by a renamed new one. A new
    /// file belongs to whoever writes it — LocalSystem, for the Windows
    /// service — and loses the original's owner and ACL. The observe endpoint
    /// admits the configuration's owner, so after the restart that follows a
    /// save the operator's tray would be locked out. The backup covers a crash
    /// mid-write.
    pub fn write(&mut self, path: &Path) -> Result<()> {
        let original = std::fs::read_to_string(path)
            .with_context(|| format!("Cannot read {}", path.display()))?;
        let mut doc: DocumentMut = original
            .parse()
            .with_context(|| format!("Cannot parse {}", path.display()))?;

        self.apply(&mut doc);

        let backup = backup_path(path);
        std::fs::write(&backup, &original)
            .with_context(|| format!("Cannot write backup {}", backup.display()))?;

        // Truncate an existing file rather than create one: `OpenOptions`
        // without `create` keeps the security descriptor intact.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(path)
            .with_context(|| format!("Cannot open {} for writing", path.display()))?;
        file.write_all(doc.to_string().as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("Cannot write {}", path.display()))?;

        Ok(())
    }
}

/// Where [`ConfigDraft::write`] keeps the previous contents.
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bak");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration with comments, an unrelated key and a deliberate layout
    /// — everything a round-trip is supposed to leave alone.
    const SAMPLE: &str = r#"# Gateway for the radiology department.
# Contact: imaging-ops@example.org

[frontend]
mode = "both"

[frontend.scp]
ae_title = "DEPT-GW"       # advertised to modalities
host = "0.0.0.0"
port = 11112
max_associations = 200

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"

[backend]
mode = "archive"

[archive]
dir = "./dicom-archive"
accept_any_aet = true

[log]
level = "info"

# Somebody else's table; not ours to touch.
[custom]
note = "keep me"
"#;

    fn written(draft: &mut ConfigDraft, original: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, original).unwrap();
        draft.write(&path).unwrap();
        std::fs::read_to_string(&path).unwrap()
    }

    fn draft_of(text: &str) -> ConfigDraft {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        ConfigDraft::read(&path).expect("sample parses")
    }

    #[test]
    fn reading_a_config_fills_the_draft() {
        let draft = draft_of(SAMPLE);
        assert_eq!(draft.scp.ae_title, "DEPT-GW");
        assert_eq!(draft.scp.port, "11112");
        assert_eq!(draft.scp.max_assoc, "200");
        assert_eq!(draft.frontend.mode, 2, "both");
        assert_eq!(draft.frontend.bind_addr, "0.0.0.0:8080");
        assert_eq!(draft.backend.mode, 0, "archive");
        assert!(draft.archive.accept_any_aet);
        assert_eq!(draft.log.level, 2, "info");
        assert_eq!(draft.name, "");
    }

    #[test]
    fn the_name_is_written_ahead_of_every_table_and_removed_when_blank() {
        let mut draft = draft_of(SAMPLE);
        draft.name = "  Department gateway ".into();
        let text = written(&mut draft, SAMPLE);
        let name = text.find("name = \"Department gateway\"").expect("name written");
        assert!(name < text.find('[').unwrap(), "name must precede the first table:\n{text}");
        assert_eq!(draft_of(&text).name, "Department gateway");

        let mut draft = draft_of(&text);
        draft.name.clear();
        let text = written(&mut draft, &text);
        assert!(!text.contains("Department gateway"), "{text}");
    }

    /// The save an operator makes after clearing the field by accident. It has
    /// to fail here, not at the restart that follows it.
    #[test]
    fn an_empty_bind_address_is_refused_before_it_reaches_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();

        let mut draft = ConfigDraft::read(&path).expect("sample parses");
        draft.frontend.bind_addr = String::new();
        let err = draft.write_checked(&path).unwrap_err().to_string();
        assert!(err.contains("bind_addr is empty"), "{err}");

        // And the file is untouched: a refused save is not a half-save.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SAMPLE);
    }

    /// The other half of refusing the save: whatever did reach the file —
    /// hand-edited, or written by an older build — still has to open, or there
    /// is nowhere left to repair it from.
    #[test]
    fn a_config_the_gateway_refuses_still_opens_in_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE.replace(r#"bind_addr = "0.0.0.0:8080""#, r#"bind_addr = """#))
            .unwrap();

        assert!(config::load(&path).is_err(), "the gateway must refuse this file");
        let draft = ConfigDraft::read(&path).expect("the editor must still open it");
        assert_eq!(draft.frontend.bind_addr, "");
        assert_eq!(draft.scp.ae_title, "DEPT-GW", "the rest of the file is intact");
    }

    #[test]
    fn a_config_that_never_audited_gets_no_atna_section() {
        let mut draft = draft_of(SAMPLE);
        assert!(!draft.atna.repository && !draft.atna.sender);
        assert!(!written(&mut draft, SAMPLE).contains("atna"));
    }

    /// Strict mode is checked before anything is written: the sample's plain
    /// listeners make the save fail and name what to change.
    #[test]
    fn enforce_is_written_only_when_on_and_checked_before_saving() {
        let mut draft = draft_of(SAMPLE);
        draft.atna.enforce = true;
        let on = written(&mut draft, SAMPLE);
        assert!(on.contains("enforce = true"), "{on}");
        assert!(draft_of(&on).atna.enforce);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();
        let err = format!("{:#}", draft.check(&path).unwrap_err());
        assert!(err.contains("ITI-19") && err.contains("tls_client_auth_dimse"), "{err}");

        let mut draft = draft_of(&on);
        draft.atna.enforce = false;
        assert!(!written(&mut draft, &on).contains("enforce"));
    }

    #[test]
    fn switching_the_audit_trail_on_and_off_keeps_its_settings() {
        let mut draft = draft_of(SAMPLE);
        draft.atna.repository = true;
        draft.atna.sender = true;
        draft.atna.host = "arr.example.org".into();
        draft.atna.transport = 1;
        let on = written(&mut draft, SAMPLE);
        let cfg: Config = toml::from_str(&on).expect("the gateway accepts the result");
        assert!(cfg.audit_repository().is_some());
        let sender = cfg.audit_sender().expect("sending");
        assert_eq!((sender.host.as_str(), sender.port()), ("arr.example.org", 514));
        let atna: toml::Table = toml::from_str::<toml::Table>(&on).unwrap()["atna"].as_table().unwrap().clone();
        assert!(atna.values().filter_map(|v| v.as_table()).all(|t| !t.contains_key("enabled")), "on is the default: {atna:?}");

        let mut draft = draft_of(&on);
        assert!(draft.atna.repository && draft.atna.sender);
        assert_eq!(draft.atna.repository_db, "", "the default database is not written out");
        draft.atna.repository = false;
        draft.atna.sender = false;
        let off = written(&mut draft, &on);
        let cfg: Config = toml::from_str(&off).unwrap();
        assert!(cfg.audit_repository().is_none() && cfg.audit_sender().is_none());
        assert_eq!(cfg.atna.audit.unwrap().host, "arr.example.org", "kept for switching it on again");
    }

    #[test]
    fn the_audit_receiver_round_trips() {
        let mut draft = draft_of(SAMPLE);
        draft.atna.repository = true;
        draft.atna.listen_tls = "0.0.0.0:6514".into();
        draft.atna.allowed_networks = " 10.20.0.0/16, ,192.0.2.7 ".into();
        let on = written(&mut draft, SAMPLE);
        let cfg: Config = toml::from_str(&on).unwrap();
        let repo = cfg.audit_repository().unwrap();
        assert_eq!(repo.listen_tls.as_deref(), Some("0.0.0.0:6514"));
        assert_eq!(repo.listen_udp, None, "blank is not written");
        assert_eq!(repo.allowed_networks, ["10.20.0.0/16", "192.0.2.7"]);

        let mut draft = draft_of(&on);
        assert_eq!(draft.atna.allowed_networks, "10.20.0.0/16, 192.0.2.7");
        draft.atna.listen_tls.clear();
        draft.atna.allowed_networks.clear();
        let off = written(&mut draft, &on);
        let repo = toml::from_str::<Config>(&off).unwrap().atna.repository.unwrap();
        assert!(repo.listen_tls.is_none() && repo.allowed_networks.is_empty(), "cleared fields remove their keys");
    }

    #[test]
    fn the_change_feed_is_not_recorded_by_default_and_no_section_is_written() {
        let mut draft = draft_of(SAMPLE);
        assert!(!draft.performance.is_recorded("changes"));
        assert!(draft.performance.is_recorded("c_find"));
        let out = written(&mut draft, SAMPLE);
        assert!(!out.contains("[performance]"), "unexpected section:\n{out}");
    }

    #[test]
    fn changing_what_is_recorded_writes_a_section_the_gateway_accepts() {
        let mut draft = draft_of(SAMPLE);
        draft.performance.set_recorded("changes", true);
        draft.performance.set_recorded("c_echo", false);
        draft.performance.set_recorded("c_echo", false);

        let out = written(&mut draft, SAMPLE);

        assert!(out.contains("[performance]"));
        let reloaded: Config = toml::from_str(&out).expect("the gateway accepts the result");
        assert_eq!(reloaded.performance.exclude, ["c_echo"], "no duplicate, no change feed");
    }

    #[test]
    fn recording_everything_is_kept_as_an_empty_list_rather_than_the_default() {
        let original = format!("{SAMPLE}\n[performance]\nexclude = [\"changes\"]\n");
        let mut draft = draft_of(&original);
        draft.performance.set_recorded("changes", true);

        let out = written(&mut draft, &original);

        let reloaded: Config = toml::from_str(&out).unwrap();
        assert!(reloaded.performance.exclude.is_empty(), "dropping the table would bring the default back:\n{out}");
    }

    #[test]
    fn an_exclusion_this_editor_does_not_know_survives_a_save() {
        let original = format!("{SAMPLE}\n[performance]\nexclude = [\"changes\", \"from_a_newer_gateway\"]\n");
        let mut draft = draft_of(&original);
        draft.performance.set_recorded("c_find", false);

        let out = written(&mut draft, &original);

        let reloaded: Config = toml::from_str(&out).unwrap();
        assert_eq!(reloaded.performance.exclude, ["changes", "from_a_newer_gateway", "c_find"]);
    }

    #[test]
    fn switching_rendering_off_is_written_and_back_on_leaves_no_section() {
        let mut draft = draft_of(SAMPLE);
        assert!(draft.render.enabled, "a configuration without [render] renders");
        let out = written(&mut draft, SAMPLE);
        assert!(!out.contains("[render]"), "unexpected section:\n{out}");

        draft.render.enabled = false;
        let off = written(&mut draft, SAMPLE);
        let reloaded: Config = toml::from_str(&off).expect("the gateway accepts the result");
        assert!(!reloaded.render.enabled);
        assert!(!draft_of(&off).render.enabled);

        let mut draft = draft_of(&off);
        draft.render.enabled = true;
        let on = written(&mut draft, &off);
        assert!(!on.contains("[render]"), "only defaults left:\n{on}");
        assert!(toml::from_str::<Config>(&on).unwrap().render.enabled);
    }

    #[test]
    fn a_file_only_render_limit_survives_the_switch() {
        let original = format!("{SAMPLE}\n[render]\nmax_decoded_bytes = 1048576\n");
        let mut draft = draft_of(&original);
        draft.render.enabled = true;
        let out = written(&mut draft, &original);
        let reloaded: Config = toml::from_str(&out).unwrap();
        assert_eq!(reloaded.render.max_decoded_bytes, 1 << 20);
        assert!(reloaded.render.enabled);
    }

    #[test]
    fn a_config_without_an_admin_section_does_not_grow_one() {
        // Most deployments never want the browser UI. Saving from either editor
        // must not start writing `[admin]` into their files.
        let mut draft = draft_of(SAMPLE);
        assert!(!draft.admin.enabled);
        let out = written(&mut draft, SAMPLE);
        assert!(!out.contains("[admin]"), "unexpected section:\n{out}");
    }

    #[test]
    fn switching_the_admin_ui_on_writes_a_section_the_gateway_accepts() {
        let mut draft = draft_of(SAMPLE);
        draft.admin.enabled = true;
        draft.admin.bind_addr = "127.0.0.1:9443".into();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();
        // `write_checked` parses and validates the rendered result, so this
        // covers the whole chain the editors use: draft to file to `Config`.
        draft.write_checked(&path).expect("the result must be loadable");

        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("[admin]"));
        assert!(out.contains("enabled = true"));
        assert!(out.contains(r#"bind_addr = "127.0.0.1:9443""#));

        // And the gateway reads back exactly what was asked for.
        let reloaded = config::load(&path).expect("loads");
        assert!(reloaded.admin.enabled);
        assert_eq!(reloaded.admin.bind_addr, "127.0.0.1:9443");
        assert_eq!(
            reloaded.admin.browse_url().as_deref(),
            Some("http://127.0.0.1:9443/")
        );
    }

    #[test]
    fn switching_the_admin_ui_off_is_recorded_rather_than_dropped() {
        // The presence check cannot be on the flag alone: a file that already
        // has the table must be able to record `enabled = false`, or unticking
        // the box would silently leave the UI on.
        let original = format!("{SAMPLE}\n[admin]\nenabled = true\nbind_addr = \"127.0.0.1:8443\"\n");
        let mut draft = draft_of(&original);
        assert!(draft.admin.enabled);

        draft.admin.enabled = false;
        let out = written(&mut draft, &original);
        assert!(out.contains("enabled = false"), "got:\n{out}");
    }

    #[test]
    fn admin_accounts_survive_an_edit_that_does_not_touch_them() {
        // The editor deliberately has no field for a password hash; saving must
        // therefore leave the accounts exactly where they are.
        let original = format!(
            "{SAMPLE}\n[admin]\nenabled = true\n\n[[admin.users]]\n\
             name = \"ops\"\npassword_hash = \"$argon2id$v=19$m=1,t=1,p=1$c2FsdA$h\"\n"
        );
        let mut draft = draft_of(&original);
        draft.admin.bind_addr = "127.0.0.1:9999".into();

        let out = written(&mut draft, &original);
        assert!(out.contains("[[admin.users]]"));
        assert!(out.contains(r#"name = "ops""#));
        assert!(out.contains("$argon2id$v=19$m=1,t=1,p=1$c2FsdA$h"));
    }

    /// The whole reason writes go through `toml_edit`: an operator's comments
    /// are often the only record of why a value is what it is.
    #[test]
    fn a_save_preserves_comments_and_foreign_tables() {
        let mut draft = draft_of(SAMPLE);
        let out = written(&mut draft, SAMPLE);

        assert!(out.contains("# Gateway for the radiology department."));
        assert!(out.contains("# Contact: imaging-ops@example.org"));
        assert!(out.contains("# advertised to modalities"));
        assert!(out.contains("# Somebody else's table; not ours to touch."));
        assert!(out.contains("[custom]"));
        assert!(out.contains("note = \"keep me\""));
    }

    /// Pipelines (plan 33) are configured in the file only; a save from the
    /// editor must keep them.
    #[test]
    fn pipelines_survive_a_save_from_the_editor() {
        let original = format!(
            "{SAMPLE}\n[[frontend.scp.pipelines]]\nae_title = \"ADD-ATTRS\"\nscript = \"hooks.rhai\"\n\
             [frontend.scp.pipelines.params]\nsuffix = \" [GW]\"\n"
        );
        let mut draft = draft_of(&original);
        draft.scp.ae_title = "NEW-AET".to_string();
        let out = written(&mut draft, &original);
        let cfg: Config = toml::from_str(&out).expect("still parses");
        assert_eq!(cfg.frontend.scp.ae_title, "NEW-AET");
        assert_eq!(cfg.frontend.scp.pipelines.len(), 1, "{out}");
        let params = &cfg.frontend.scp.pipelines[0].params;
        assert_eq!(params.get("suffix").and_then(|v| v.as_str()), Some(" [GW]"));
    }

    #[test]
    fn pipelines_edited_in_the_draft_are_written_with_nested_params() {
        let mut draft = draft_of(SAMPLE);
        draft.pipelines = vec![
            PipelineEdit {
                ae_title: "FILL-IN".into(),
                script: "pipelines/fill.rhai".into(),
                files: String::new(),
                params: "[defaults]\nInstitutionName = \"Example Hospital\"\n".into(),
            },
            PipelineEdit {
                ae_title: "SUFFIX".into(),
                script: "pipelines/suffix.rhai".into(),
                files: "pipelines/files".into(),
                params: "suffix = \" [GW]\"\nlimit = 3\n".into(),
            },
        ];
        let out = written(&mut draft, SAMPLE);
        let cfg: Config = toml::from_str(&out).expect("parses");
        let p = &cfg.frontend.scp.pipelines;
        assert_eq!(p.len(), 2, "{out}");
        assert_eq!(p[0].params["defaults"]["InstitutionName"].as_str(), Some("Example Hospital"), "{out}");
        assert!(!out.contains("[frontend.scp.pipelines.params]

[frontend.scp.pipelines.params.defaults]"),
                "no empty header: {out}");
        assert!(p[0].files.is_none());
        assert_eq!(p[1].params["limit"].as_integer(), Some(3));
        assert_eq!(p[1].files.as_deref(), Some(Path::new("pipelines/files")));

        let reread = draft_of(&out);
        assert_eq!(reread.pipelines.len(), 2);
        assert_eq!(reread.pipelines[0].params_table().unwrap(), p[0].params);

        draft.pipelines.clear();
        let out = written(&mut draft, &out);
        assert!(!out.contains("pipelines"), "{out}");
    }

    #[test]
    fn params_that_are_not_toml_are_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();
        let mut draft = ConfigDraft::read(&path).unwrap();
        draft.pipelines = vec![PipelineEdit {
            ae_title: "BROKEN".into(),
            script: "x.rhai".into(),
            files: String::new(),
            params: "suffix = ".into(),
        }];
        let err = draft.check(&path).unwrap_err();
        assert!(format!("{err:#}").contains("pipeline BROKEN: params are not valid TOML"), "{err:#}");
    }

    #[test]
    fn an_edited_field_lands_in_the_file_and_nothing_else_moves() {
        let mut draft = draft_of(SAMPLE);
        draft.scp.ae_title = "NEW-AET".to_string();
        let out = written(&mut draft, SAMPLE);

        assert!(out.contains("NEW-AET"), "{out}");
        assert!(!out.contains("DEPT-GW"), "{out}");
        assert!(out.contains("port = 11112"), "untouched values stay: {out}");
        assert!(out.contains("# advertised to modalities"), "{out}");
    }

    /// Reading back what was written must produce the same draft, or an editor
    /// would show something different from what it just saved.
    #[test]
    fn a_draft_survives_a_write_and_read_round_trip() {
        let mut draft = draft_of(SAMPLE);
        draft.scp.ae_title = "ROUNDTRIP".to_string();
        draft.frontend.path = "/wado".to_string();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();
        draft.write(&path).unwrap();

        let reread = ConfigDraft::read(&path).expect("the file we just wrote parses");
        assert_eq!(reread.scp.ae_title, "ROUNDTRIP");
        assert_eq!(reread.frontend.path, "/wado");
        assert_eq!(reread.scp.port, draft.scp.port);
        assert_eq!(reread.frontend.mode, draft.frontend.mode);
        assert_eq!(reread.archive.dir, draft.archive.dir);
    }

    #[test]
    fn the_previous_contents_are_kept_beside_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();

        let mut draft = ConfigDraft::read(&path).unwrap();
        draft.scp.ae_title = "CHANGED".to_string();
        draft.write(&path).unwrap();

        let backup = std::fs::read_to_string(backup_path(&path)).expect("a backup exists");
        assert_eq!(backup, SAMPLE, "the backup is the file as it was");
        assert!(std::fs::read_to_string(&path).unwrap().contains("CHANGED"));
    }

    #[test]
    fn no_temporary_file_is_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, SAMPLE).unwrap();

        let mut draft = ConfigDraft::read(&path).unwrap();
        draft.write(&path).unwrap();

        assert!(!dir.path().join("config.toml.new").exists());
    }

    /// A blank optional field removes its key so the gateway keeps deriving the
    /// value, rather than freezing today's derived number into the file.
    #[test]
    fn a_blank_derived_cap_is_written_as_an_absent_key() {
        let mut draft = draft_of(SAMPLE);
        draft.scp.max_assoc_per_peer = String::new();
        let out = written(&mut draft, SAMPLE);
        assert!(!out.contains("max_associations_per_peer"), "{out}");

        draft.scp.max_assoc_per_peer = "4".to_string();
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains("max_associations_per_peer = 4"), "{out}");
    }

    #[test]
    fn public_url_cors_origins_and_the_retrieve_cache_round_trip() {
        let mut draft = draft_of(SAMPLE);
        assert!(draft.dimse_client.cache.retrieve_cache, "on by default, as in the gateway");
        draft.frontend.public_url = " https://pacs.example.org/dicomweb ".to_string();
        draft.frontend.cors_allowed_origins = "http://localhost:3000\nhttp://viewer:8080".to_string();
        draft.backend.mode = 2;
        draft.dimse_client.cache.retrieve_cache = false;
        draft.dimse_client.cache.retrieve_cache_idle_secs = "60".to_string();
        draft.dimse_client.host = "pacs".to_string();
        draft.dimse_client.port = "104".to_string();
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains(r#"cors_allowed_origins = ["http://localhost:3000", "http://viewer:8080"]"#), "{out}");
        let reread = draft_of(&out);
        assert!(!out.contains("encoding"), "defaults write no key: {out}");
        assert_eq!(reread.frontend.public_url, "https://pacs.example.org/dicomweb");
        assert_eq!(reread.frontend.cors_allowed_origins, "http://localhost:3000\nhttp://viewer:8080");
        assert!(!reread.dimse_client.cache.retrieve_cache);
        assert_eq!(reread.dimse_client.cache.retrieve_cache_idle_secs, "60");
        assert_eq!(reread.dimse_client.cache.retrieve_cache_max_age_secs, "3600");
    }

    #[test]
    fn encodings_round_trip_and_the_defaults_write_no_key() {
        let mut draft = draft_of(SAMPLE);
        assert_eq!((draft.frontend.encoding, draft.dw_backend.encoding), (0, 0), "both / binary");
        draft.frontend.encoding = 2;
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains(r#"encoding = "json""#), "{out}");
        assert_eq!(draft_of(&out).frontend.encoding, 2);

        draft.backend.mode = 1;
        draft.dw_backend.endpoint = "http://pacs:8042".to_string();
        draft.dw_backend.encoding = 1;
        let out = written(&mut draft, SAMPLE);
        let reread = draft_of(&out);
        assert_eq!(reread.dw_backend.encoding, 1, "{out}");
        let parsed: Config = toml::from_str(&out).unwrap();
        assert_eq!(parsed.dicomweb.unwrap().encoding, BackendEncoding::Json);

        draft.frontend.encoding = 0;
        draft.dw_backend.encoding = 0;
        let out = written(&mut draft, &out);
        assert!(!out.contains("encoding ="), "{out}");
    }

    #[test]
    fn the_dicomweb_backends_retrieve_cache_round_trips() {
        let mut draft = draft_of(SAMPLE);
        draft.frontend.mode = 1;
        draft.backend.mode = 1;
        draft.dw_backend.endpoint = "http://pacs:8042".to_string();
        assert!(draft.dw_backend.cache.retrieve_cache, "on by default, as in the gateway");
        draft.dw_backend.cache.retrieve_cache = false;
        draft.dw_backend.cache.retrieve_cache_max_bytes = "1000".to_string();
        let out = written(&mut draft, SAMPLE);
        let parsed: Config = toml::from_str(&out).unwrap();
        let cache = parsed.dicomweb.unwrap().cache;
        assert!(!cache.retrieve_cache, "{out}");
        assert_eq!((cache.retrieve_cache_max_bytes, cache.retrieve_cache_idle_secs), (1000, 600));
        let reread = draft_of(&out);
        assert!(!reread.dw_backend.cache.retrieve_cache);
        assert_eq!(reread.dw_backend.cache.retrieve_cache_max_bytes, "1000");
    }

    #[test]
    fn extra_sop_classes_are_written_as_a_list_and_read_back_one_per_line() {
        let mut draft = draft_of(SAMPLE);
        draft.scp.extra_sop_classes = "1.2.3.4\n\n 1.2.3.5, 1.2.3.6 ".to_string();
        draft.scp.accept_unknown_sop_classes = true;
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains(r#"extra_sop_classes = ["1.2.3.4", "1.2.3.5", "1.2.3.6"]"#), "{out}");
        assert!(out.contains("accept_unknown_sop_classes = true"), "{out}");

        let reread = draft_of(&out);
        assert_eq!(reread.scp.extra_sop_classes, "1.2.3.4\n1.2.3.5\n1.2.3.6");
        assert!(reread.scp.accept_unknown_sop_classes);

        draft.scp.extra_sop_classes = " \n".to_string();
        draft.scp.accept_unknown_sop_classes = false;
        let out = written(&mut draft, &out);
        assert!(!out.contains("extra_sop_classes"), "{out}");
        assert!(!out.contains("accept_unknown_sop_classes"), "{out}");
    }

    #[test]
    fn compressed_transfer_syntaxes_are_omitted_at_the_default_and_written_empty_when_off() {
        let mut draft = draft_of(SAMPLE);
        assert_eq!(draft.scp.compressed_transfer_syntaxes, "1.2.840.10008.1.2.5", "RLE by default");
        let out = written(&mut draft, SAMPLE);
        assert!(!out.contains("compressed_transfer_syntaxes"), "{out}");

        draft.scp.compressed_transfer_syntaxes = String::new();
        let out = written(&mut draft, &out);
        assert!(out.contains("compressed_transfer_syntaxes = []"), "{out}");
        assert_eq!(draft_of(&out).scp.compressed_transfer_syntaxes, "", "off survives a reload");

        draft.scp.compressed_transfer_syntaxes = "1.2.840.10008.1.2.5".to_string();
        let out = written(&mut draft, &out);
        assert!(!out.contains("compressed_transfer_syntaxes"), "{out}");
    }

    #[test]
    fn cmove_associations_round_trip_and_a_blank_override_writes_no_key() {
        let mut draft = draft_of(SAMPLE);
        assert_eq!(draft.scp.cmove_associations, "5");
        draft.scp.cmove_associations = "3".to_string();
        draft.move_destinations = vec![
            MoveDestEdit { ae_title: "WS".into(), host: "h".into(), port: "104".into(),
                           max_associations: "8".into(), ..Default::default() },
            MoveDestEdit { ae_title: "OTHER".into(), host: "h".into(), port: "105".into(),
                           ..Default::default() },
        ];
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains("cmove_associations = 3"), "{out}");
        assert_eq!(out.matches("max_associations = 8").count(), 1, "{out}");

        let reread = draft_of(&out);
        assert_eq!(reread.scp.cmove_associations, "3");
        assert_eq!(reread.move_destinations[0].max_associations, "8");
        assert_eq!(reread.move_destinations[1].max_associations, "");
    }

    #[test]
    fn disabled_services_round_trip_and_all_on_writes_no_key() {
        let mut draft = draft_of(SAMPLE);
        assert!(draft.scp.services.is_enabled("c_get"));
        draft.scp.services.set_enabled("c_get", false);
        draft.frontend.services.set_enabled("stow", false);
        let out = written(&mut draft, SAMPLE);
        assert!(out.contains(r#"disabled_services = ["c_get"]"#), "{out}");
        assert!(out.contains(r#"disabled_services = ["stow"]"#), "{out}");

        let mut reread = draft_of(&out);
        assert!(!reread.scp.services.is_enabled("c_get"));
        assert!(!reread.frontend.services.is_enabled("stow"));

        reread.scp.services.set_enabled("c_get", true);
        reread.frontend.services.set_enabled("stow", true);
        let out = written(&mut reread, &out);
        assert!(!out.contains("disabled_services"), "{out}");
    }

    /// Enabling authentication without a key mints one — and the draft has to
    /// keep it, because the editor must show the operator what it wrote.
    #[test]
    fn enabling_auth_mints_a_signing_key_the_draft_keeps() {
        let mut draft = draft_of(SAMPLE);
        draft.auth.enabled = true;
        assert!(draft.auth.secret_key.is_empty());

        let out = written(&mut draft, SAMPLE);
        assert_eq!(draft.auth.secret_key.len(), 64, "32 bytes of hex");
        assert!(out.contains(&draft.auth.secret_key), "{out}");
    }

    /// Everything plan 31 records survives a write and read, and the defaults
    /// write no keys.
    #[test]
    fn onboarding_fields_round_trip() {
        let mut draft = draft_of(SAMPLE);
        let text = written(&mut draft, SAMPLE);
        for key in ["bind_identity", "tls_crl", "send_rs_url", "tls_client_ca", "cert_serial"] {
            assert!(!text.contains(key), "{key} written by default:\n{text}");
        }

        draft.auth.enabled = true;
        draft.auth.bind_identity = false;
        draft.auth.clients = vec![ClientAuthEdit {
            ae_title: "CT1".into(),
            description: "Scanner".into(),
            token_hash: "ab".repeat(32),
            cert_serial: "0a0b".into(),
            cert_fingerprint: "cd".repeat(32),
            cert_not_after: "2027-09-29T00:00:00Z".into(),
            created: "2026-09-29T00:00:00Z".into(),
        }];
        draft.frontend.tls_crl = "pki/config/crl.pem".into();
        draft.admin.tls_client_ca = "operator-ca.pem".into();
        draft.move_destinations = vec![MoveDestEdit {
            ae_title: "CT1".into(),
            host: "10.0.0.9".into(),
            port: "104".into(),
            send_rs_url: "https://ct1.example.org/dicomweb".into(),
            ..Default::default()
        }];
        let text = written(&mut draft, SAMPLE);
        let reread = draft_of(&text);
        assert!(!reread.auth.bind_identity);
        assert_eq!(reread.auth.clients, draft.auth.clients);
        assert!(reread.frontend.tls_crl.ends_with("pki/config/crl.pem"), "{}", reread.frontend.tls_crl);
        assert!(reread.admin.tls_client_ca.ends_with("operator-ca.pem"));
        assert_eq!(reread.move_destinations[0].send_rs_url, "https://ct1.example.org/dicomweb");
    }

    #[test]
    fn a_legacy_top_level_scp_table_is_removed() {
        // It parses as valid TOML but the gateway ignores it, so leaving it in
        // place would show an AE title that nothing reads.
        let legacy = format!("[scp]\nae_title = \"OLD\"\n\n{SAMPLE}");
        let mut draft = draft_of(&legacy);
        let out = written(&mut draft, &legacy);
        assert!(!out.contains("\"OLD\""), "{out}");
        assert!(out.contains("[frontend.scp]"), "{out}");
    }
}

