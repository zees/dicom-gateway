//! DIMSE association lifecycle (SCU — outbound connections to a PACS).
//!
//! Each call to `establish_association` opens a new TCP connection and
//! negotiates a DICOM association.  Call sites run inside
//! `tokio::task::spawn_blocking`; tokio's blocking thread pool provides the
//! parallelism — one blocking thread per concurrent QIDO request.

use dicom_ul::ClientAssociationOptions;
use tracing::debug;

use crate::config::DimseClientConfig;
use crate::error::{BrokerError, Result};

use std::net::TcpStream;
use std::time::Duration;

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

// ─── Association establishment ────────────────────────────────────────────────

/// Open a new DIMSE association to the configured PACS and negotiate the
/// presentation contexts needed for C-FIND operations.
///
/// **This function blocks** — it must be called from inside
/// `tokio::task::spawn_blocking`.
pub fn establish_association(
    cfg: &DimseClientConfig,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association"
    );

    ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .establish(addr)
        .map_err(|e| BrokerError::Dimse(e.to_string()))
}

/// Open a DIMSE association negotiating Study Root C-GET plus a broad set of
/// storage SOP classes so the PACS can send C-STORE sub-operations back on the
/// same association (PS3.4 §C.4.3).
///
/// **This function blocks.**
pub fn establish_association_cget(
    cfg: &DimseClientConfig,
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
            vec![EXPLICIT_VR_LE, IMPLICIT_VR_LE],
        );
    }

    options
        .establish(addr)
        .map_err(|e| BrokerError::Dimse(e.to_string()))
}

/// Open a DIMSE association negotiating the given `(abstract_syntax, transfer_syntax)`
/// pairs for outbound C-STORE operations (STOW-RS → PACS).
///
/// **This function blocks.**
pub fn establish_association_cstore(
    cfg: &DimseClientConfig,
    sop_classes: &[(String, String)],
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

    options
        .establish(addr)
        .map_err(|e| BrokerError::Dimse(e.to_string()))
}
