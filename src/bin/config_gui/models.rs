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

// The certificate types are the library's: an editor describes a certificate
// the same way wherever it runs, and the probes hand these back directly.
pub use dicom_gateway::pki::CertDetails;
pub use dicom_gateway::probe::cert::{BackendTlsTarget, RetrievedServerCert};

// The fields being edited, and the labels their dropdowns index into, are the
// library's: the browser editor writes the same file from the same model.
pub use dicom_gateway::config_edit::draft::{
    AllowedCallerEdit, ArchiveEdit, AuthEdit, ClientAuthEdit, ConfigDraft,
    DicomWebBackendEdit, DimseClientEdit, MoveDestEdit, AUTH_MODES, BACKEND_MODES, FHIR_MODES,
    FRONTEND_CLIENT_AUTH_MODES, FRONTEND_MODES, FRONTEND_TLS_VERSION_MODE_LABELS, LOG_LEVELS,
    RETRIEVE_METHODS,
};

// The same warnings the browser editor shows, from the same rules the gateway
// refuses on.
pub use dicom_gateway::config_edit::validate;

pub struct TokenDialogState {
    pub ae_title: String,
    pub token: String,
}

// ── Main app ──────────────────────────────────────────────────────────────────

pub struct ConfigApp {
    pub config_path: PathBuf,
    /// When `Some`, show the startup file-selection screen instead of the main UI.
    pub startup_files: Option<Vec<PathBuf>>,
    /// The configuration being edited. Shared with the browser editor, so a
    /// field added here appears in both.
    pub draft: ConfigDraft,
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

#[derive(Clone, Copy)]
pub enum FrontendTlsTarget {
    #[allow(dead_code)]
    Dimse,
    DicomWeb,
}

pub struct CertDialogState {
    pub target: FrontendTlsTarget,
    pub details: CertDetails,
}

pub struct BackendCertPromptState {
    pub target: BackendTlsTarget,
    pub title: String,
    pub error: String,
    pub cert: RetrievedServerCert,
}
