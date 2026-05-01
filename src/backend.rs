//! Backend abstraction: DICOMWeb forwarding, DIMSE SCU, or local file archive.

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::Semaphore;

pub mod tls;

use crate::{
    archive::store::ArchiveStore,
    config::{DicomWebConfig, DimseClientConfig},
    dicomweb::client::{echo::echo_dicomweb, qido::QidoClient, stow::StowClient, wado::WadoClient},
    dimse::scu::{client::establish_association_echo, echo::execute_cecho},
};

pub enum Backend {
    /// Forward to a DICOMWeb server (used by DIMSE SCP frontend).
    DicomWeb {
        config: Arc<DicomWebConfig>,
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

pub trait BackendTrait: Send + Sync {
    async fn echo(&self) -> Result<()>;
}

impl BackendTrait for Backend {
    async fn echo(&self) -> Result<()> {
        match self {
            Backend::DicomWeb { config, .. } => {
                echo_dicomweb(config).await?;
                Ok(())
            }
            Backend::Dimse { config, semaphore } => {
                let _permit = semaphore.acquire().await?;
                let cfg = Arc::clone(config);
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let mut assoc = establish_association_echo(&cfg)?;
                    execute_cecho(&mut assoc, 1)?;
                    let _ = assoc.abort();
                    Ok(())
                })
                .await??;
                Ok(())
            }
            Backend::LocalArchive(store) => {
                let store = Arc::clone(store);
                tokio::task::spawn_blocking(move || store.ping()).await??;
                Ok(())
            }
        }
    }
}
