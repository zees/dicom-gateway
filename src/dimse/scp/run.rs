//! DICOM SCP TCP listener.

use anyhow::{anyhow, Context, Result};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::{
    backend::Backend,
    config::{BackendMode, Config},
    dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient},
};
use super::handler::{handle_connection, reject_connection};

pub async fn run(
    config: Config,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.scp.host, config.scp.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Cannot bind DICOM SCP to {}", bind_addr))?;

    info!(
        address = %bind_addr,
        ae_title = %config.scp.ae_title,
        max_associations = config.scp.max_associations,
        "DICOM SCP listening"
    );
    info!("DICOM SCP listening on: {}@{}:{}", config.scp.ae_title, config.scp.host, config.scp.port);

    let backend: Arc<Backend> = match config.backend.mode {
        BackendMode::DicomWeb => {
            let dw = config.dicomweb.as_ref()
                .ok_or_else(|| anyhow!("[dicomweb] section missing"))?;
            info!("Backend: DICOMWeb — {}", dw.base_url);
            Arc::new(Backend::DicomWeb {
                qido: Arc::new(QidoClient::new(dw)),
                wado: Arc::new(WadoClient::new(dw)),
                stow: Arc::new(StowClient::new(dw)),
            })
        }
        BackendMode::Dimse => {
            return Err(anyhow!("backend.mode = \"dimse\" is not supported with the DIMSE SCP frontend"));
        }
        BackendMode::Archive => {
            let arc_cfg = config.archive.as_ref()
                .ok_or_else(|| anyhow!("[archive] section missing"))?;
            info!(dir = %arc_cfg.dir.display(), "Backend: local archive");
            let dir = arc_cfg.dir.clone();
            let store = tokio::task::block_in_place(|| {
                crate::archive::store::ArchiveStore::open(dir)
            })?;
            Arc::new(Backend::LocalArchive(Arc::new(store)))
        }
    };

    let config = Arc::new(config);
    let semaphore = Arc::new(Semaphore::new(config.scp.max_associations));

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer_addr)) => {
                        info!(peer = %peer_addr, "New connection");

                        let std_stream = match stream.into_std() {
                            Ok(s) => s,
                            Err(e) => {
                                error!(peer = %peer_addr, error = %e, "Failed to convert stream");
                                continue;
                            }
                        };
                        if let Err(e) = std_stream.set_nonblocking(false) {
                            error!(peer = %peer_addr, error = %e, "Failed to set blocking mode");
                            continue;
                        }

                        let permit = match Arc::clone(&semaphore).try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                warn!(
                                    peer = %peer_addr,
                                    max = config.scp.max_associations,
                                    "Max associations reached, sending A-ASSOCIATE-RJ"
                                );
                                tokio::task::spawn_blocking(move || reject_connection(std_stream));
                                continue;
                            }
                        };

                        let config = Arc::clone(&config);
                        let backend = Arc::clone(&backend);

                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = handle_connection(std_stream, &config, &backend).await {
                                error!(peer = %peer_addr, error = %e, "Connection handler error");
                            }
                        });
                    }
                    Err(e) => {
                        error!(error = %e, "Accept error");
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("SCP received shutdown signal");
                    break;
                }
            }
        }
    }

    info!("DICOM SCP stopped");
    Ok(())
}
