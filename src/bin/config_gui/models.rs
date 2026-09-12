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
use std::path::PathBuf;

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
    pub tls_version_mode: usize, // 0=tls13 1=tls13_fallback_tls12 2=tls12
    pub tls_dimse_enabled: bool,
    pub tls_dicomweb_enabled: bool,
    pub tls_cert: String,
    pub tls_key: String,
    pub tls_client_ca: String,
    pub tls_client_auth_dimse: usize, // index into FRONTEND_CLIENT_AUTH_MODES
    pub tls_client_auth_dicomweb: usize,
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
}

#[derive(Default)]
pub struct ArchiveEdit {
    pub dir: String,
    pub accept_any_aet: bool,
    pub allowed_callers: Vec<AllowedCallerEdit>,
    pub allow_delete: bool,
    pub changes: bool,
    /// Entry count; empty or unparseable falls back to the default on save.
    pub changes_retain: String,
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
}

#[derive(Default)]
pub struct LogEdit {
    pub level: usize, // 0=trace 1=debug 2=info 3=warn 4=error
    pub file: bool,
}

#[derive(Default, Clone)]
pub struct ClientAuthEdit {
    pub ae_title: String,
    pub description: String,
    pub token_hash: String,
}

#[derive(Default)]
pub struct AuthEdit {
    pub enabled: bool,
    pub mode: usize, // 0=local 1=remote (remote not yet implemented)
    pub secret_key: String,
    pub clients: Vec<ClientAuthEdit>,
}

pub struct TokenDialogState {
    pub ae_title: String,
    pub token: String,
}

// ── Main app ──────────────────────────────────────────────────────────────────

pub struct ConfigApp {
    pub config_path: PathBuf,
    /// When `Some`, show the startup file-selection screen instead of the main UI.
    pub startup_files: Option<Vec<PathBuf>>,
    pub scp: ScpEdit,
    pub frontend: FrontendEdit,
    pub fhir: FhirEdit,
    pub backend: BackendEdit,
    pub dw_backend: DicomWebBackendEdit,
    pub archive: ArchiveEdit,
    pub dimse_client: DimseClientEdit,
    pub move_destinations: Vec<MoveDestEdit>,
    pub log: LogEdit,
    pub auth: AuthEdit,
    pub token_dialog: Option<TokenDialogState>,
    pub cert_dialog: Option<CertDialogState>,
    pub backend_cert_prompt: Option<BackendCertPromptState>,
    pub status: String,
    pub status_error: bool,
    pub dimse_echo_status: String,
    pub dimse_echo_details: String,
    pub dicomweb_echo_status: String,
    pub dicomweb_echo_details: String,
    pub fhir_echo_status: String,
    pub fhir_oauth_echo_status: String,
}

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
pub const LOG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error"];

#[derive(Clone, Copy)]
pub enum FrontendTlsTarget {
    #[allow(dead_code)]
    Dimse,
    DicomWeb,
}

#[derive(Default, Clone)]
pub struct CertDetailsEdit {
    pub common_name: String,
    pub organization: String,
    pub organizational_unit: String,
    pub country: String,
    pub state_or_province: String,
    pub locality: String,
    pub san_dns_csv: String,
    pub san_ip_csv: String,
    pub valid_from_ymd: String,
    pub valid_to_ymd: String,
}

pub struct CertDialogState {
    pub target: FrontendTlsTarget,
    pub details: CertDetailsEdit,
}

#[derive(Clone, Copy)]
pub enum BackendTlsTarget {
    Dimse,
    DicomWeb,
    FhirEndpoint,
    FhirOAuth,
}

pub struct BackendCertPromptState {
    pub target: BackendTlsTarget,
    pub title: String,
    pub error: String,
    pub cert: RetrievedServerCert,
}

#[derive(Clone)]
pub struct RetrievedServerCert {
    pub host: String,
    pub port: u16,
    pub server_name_hint: String,
    pub subject: String,
    pub issuer: String,
    pub serial: String,
    pub not_before: String,
    pub not_after: String,
    pub sans: Vec<String>,
    pub chain_der: Vec<Vec<u8>>,
}
