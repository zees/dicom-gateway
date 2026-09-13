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
//! DIMSE association lifecycle (SCU — outbound connections to a PACS).
//!
//! Each call to `establish_association` opens a new TCP connection and
//! negotiates a DICOM association.  Call sites run inside
//! `tokio::task::spawn_blocking`; tokio's blocking thread pool provides the
//! parallelism — one blocking thread per concurrent QIDO request.

use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use dicom_ul::{association::client::TlsStream, ClientAssociationOptions};
use tracing::debug;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DimseClientConfig;
use crate::error::{GatewayError, Result};
use crate::dimse::{RT_SOP_CLASSES, VERIFICATION_SOP_CLASS};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);


// ─── Transfer syntax UIDs ─────────────────────────────────────────────────────

/// Implicit VR Little Endian — the universal baseline for DIMSE commands.
pub const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";
/// Explicit VR Little Endian — preferred for data.
pub const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

// ─── Abstract syntax UIDs ─────────────────────────────────────────────────────

/// Study Root Query/Retrieve — FIND (used by QIDO-RS)
pub const STUDY_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.2.1";
/// Study Root Query/Retrieve — GET (used by WADO-RS)
pub const STUDY_ROOT_GET: &str = "1.2.840.10008.5.1.4.1.2.2.3";
/// Study Root Query/Retrieve — MOVE (used by C-MOVE SCU)
pub const STUDY_ROOT_MOVE: &str = "1.2.840.10008.5.1.4.1.2.2.2";

/// Common storage SOP classes offered when negotiating C-GET sub-operation
/// receive contexts.  The PACS will only use the ones it actually needs.
pub const COMMON_STORAGE_SOP_CLASSES: &[&str] = &[
    "1.2.840.10008.5.1.4.1.1.2",    // CT Image Storage
    "1.2.840.10008.5.1.4.1.1.2.1",  // Enhanced CT Image Storage
    "1.2.840.10008.5.1.4.1.1.4",    // MR Image Storage
    "1.2.840.10008.5.1.4.1.1.4.1",  // Enhanced MR Image Storage
    "1.2.840.10008.5.1.4.1.1.1",    // CR Image Storage
    "1.2.840.10008.5.1.4.1.1.1.1",  // Digital X-Ray For Presentation
    "1.2.840.10008.5.1.4.1.1.6.1",  // Ultrasound Image Storage
    "1.2.840.10008.5.1.4.1.1.3.1",  // Ultrasound Multi-frame Image Storage
    "1.2.840.10008.5.1.4.1.1.20",   // Nuclear Medicine Image Storage
    "1.2.840.10008.5.1.4.1.1.128",  // PET Image Storage
    "1.2.840.10008.5.1.4.1.1.7",    // Secondary Capture Image Storage
    "1.2.840.10008.5.1.4.1.1.12.1", // X-Ray Angiographic Image Storage
    "1.2.840.10008.5.1.4.1.1.12.2", // X-Ray Radiofluoroscopy Image Storage
    "1.2.840.10008.5.1.4.1.1.481.1", // RT Image Storage
    "1.2.840.10008.5.1.4.1.1.481.2", // RT Dose Storage
    "1.2.840.10008.5.1.4.1.1.481.3", // RT Structure Set Storage
    "1.2.840.10008.5.1.4.1.1.481.5", // RT Plan Storage
];

/// Transfer syntaxes to offer for receiving `sop_class` as a C-GET sub-operation.
///
/// The SCP takes the first offered syntax it supports, so the order decides
/// what arrives. RT objects are offered Implicit VR LE only: attributes such as
/// DVH Data can exceed Explicit VR's 16-bit length limit, and RT objects are
/// commonly stored implicit, so asking for explicit would make the PACS
/// transcode — slowly, and not always successfully. DICOM Browser negotiates
/// the same way.
fn cget_storage_transfer_syntaxes(sop_class: &str) -> Vec<&'static str> {
    if RT_SOP_CLASSES.contains(&sop_class) {
        vec![IMPLICIT_VR_LE]
    } else {
        vec![EXPLICIT_VR_LE, IMPLICIT_VR_LE]
    }
}

// ─── Association establishment ────────────────────────────────────────────────

// dicom-ul opens the socket itself, so Nagle is switched off once the
// association is up; negotiation is a single PDU each way and cannot stall.
// See `crate::dimse::disable_nagle`.

fn without_nagle(
    mut assoc: dicom_ul::ClientAssociation<TcpStream>,
) -> dicom_ul::ClientAssociation<TcpStream> {
    crate::dimse::disable_nagle(assoc.inner_stream());
    assoc
}

fn without_nagle_tls(
    mut assoc: dicom_ul::ClientAssociation<TlsStream>,
) -> dicom_ul::ClientAssociation<TlsStream> {
    crate::dimse::disable_nagle(&assoc.inner_stream().sock);
    assoc
}

/// Open a new DIMSE association to the configured PACS and negotiate the
/// presentation contexts needed for C-FIND operations.
///
/// **This function blocks** — it must be called from inside
/// `tokio::task::spawn_blocking`.
pub fn establish_association(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish(addr)
        .map(without_nagle)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE association negotiating Study Root C-GET plus a broad set of
/// storage SOP classes so the PACS can send C-STORE sub-operations back on the
/// same association (PS3.4 §C.4.3).
///
/// **This function blocks.**
pub fn establish_association_cget(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association (C-GET)"
    );

    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);

    for sop_class in COMMON_STORAGE_SOP_CLASSES {
        options = options.with_presentation_context(
            *sop_class,
            cget_storage_transfer_syntaxes(sop_class),
        );
    }

    if let Some(tok) = token { options = options.jwt(tok); }
    options
        .establish(addr)
        .map(without_nagle)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE-TLS association negotiating Study Root C-FIND.
/// Requires `cfg.tls_server_name` to be set.
///
/// **This function blocks.**
pub fn establish_association_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish_tls(addr)
        .map(without_nagle_tls)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE association negotiating Study Root C-MOVE.
///
/// **This function blocks.**
pub fn establish_association_cmove(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association (C-MOVE)"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(
            STUDY_ROOT_MOVE,
            vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE],
        );
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish(addr)
        .map(without_nagle)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE-TLS association negotiating Study Root C-MOVE.
///
/// **This function blocks.**
pub fn establish_association_cmove_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association (C-MOVE)"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(
            STUDY_ROOT_MOVE,
            vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE],
        )
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish_tls(addr)
        .map(without_nagle_tls)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE-TLS association negotiating Study Root C-GET plus storage SOP classes.
///
/// **This function blocks.**
pub fn establish_association_cget_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association (C-GET)"
    );
    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .tls_config(tls)
        .server_name(server_name);
    for sop_class in COMMON_STORAGE_SOP_CLASSES {
        options = options.with_presentation_context(
            *sop_class,
            cget_storage_transfer_syntaxes(sop_class),
        );
    }
    if let Some(tok) = token { options = options.jwt(tok); }
    options
        .establish_tls(addr)
        .map(without_nagle_tls)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE-TLS association for outbound C-STORE operations.
///
/// **This function blocks.**
pub fn establish_association_cstore_tls(
    cfg: &DimseClientConfig,
    sop_classes: &[(String, String)],
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        n_sop_classes = sop_classes.len(),
        "Opening DIMSE-TLS association (C-STORE)"
    );
    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .tls_config(tls)
        .server_name(server_name);
    for (abs_syn, ts) in sop_classes {
        options = options.with_presentation_context(
            abs_syn.as_str(),
            vec![ts.as_str(), EXPLICIT_VR_LE],
        );
    }
    if let Some(tok) = token { options = options.jwt(tok); }
    options
        .establish_tls(addr)
        .map(without_nagle_tls)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

// ─── TLS config builder ───────────────────────────────────────────────────────

fn build_client_tls(cfg: &DimseClientConfig) -> anyhow::Result<Arc<rustls::ClientConfig>> {
    tls::build_rustls_client_config(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })
}

/// Open a DIMSE association negotiating Verification SOP Class for C-ECHO.
pub fn establish_association_echo(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association (C-ECHO)"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish(addr)
        .map(without_nagle)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE-TLS association negotiating Verification SOP Class for C-ECHO.
pub fn establish_association_echo_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association (C-ECHO)"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    opts.establish_tls(addr)
        .map(without_nagle_tls)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}

/// Open a DIMSE association negotiating the given `(abstract_syntax, transfer_syntax)`
/// pairs for outbound C-STORE operations (STOW-RS → PACS).
///
/// **This function blocks.**
pub fn establish_association_cstore(
    cfg: &DimseClientConfig,
    sop_classes: &[(String, String)],
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        n_sop_classes = sop_classes.len(),
        "Opening DIMSE association (C-STORE)"
    );

    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT);

    for (abs_syn, ts) in sop_classes {
        options = options.with_presentation_context(
            abs_syn.as_str(),
            vec![ts.as_str(), EXPLICIT_VR_LE],
        );
    }

    if let Some(tok) = token { options = options.jwt(tok); }
    options
        .establish(addr)
        .map(without_nagle)
        .map_err(|e| GatewayError::Dimse(e.to_string()))
}
