//! Backend abstraction: DICOMWeb forwarding or local file archive.

use std::sync::Arc;

use crate::{
    archive::store::ArchiveStore,
    dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient},
};

pub enum Backend {
    DicomWeb {
        qido: Arc<QidoClient>,
        wado: Arc<WadoClient>,
        stow: Arc<StowClient>,
    },
    LocalArchive(Arc<ArchiveStore>),
}
