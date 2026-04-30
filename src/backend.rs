//! Backend abstraction: DICOMWeb forwarding, DIMSE SCU, or local file archive.

use std::sync::Arc;

use tokio::sync::Semaphore;

pub mod tls;

use crate::{
    archive::store::ArchiveStore,
    config::DimseClientConfig,
    dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient},
};

pub enum Backend {
    /// Forward to a DICOMWeb server (used by DIMSE SCP frontend).
    DicomWeb {
        qido: Arc<QidoClient>,
        wado: Arc<WadoClient>,
        stow: Arc<StowClient>,
    },
    /// Reach a PACS via DIMSE SCU (used by DICOMWeb HTTP frontend).
    Dimse {
        config: Arc<DimseClientConfig>,
        semaphore: Arc<Semaphore>,
    },
    /// Local file archive backed by SQLite (used by both frontends).
    LocalArchive(Arc<ArchiveStore>),
}
