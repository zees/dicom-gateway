//! DICOM SCP TCP listener.
//!
//! Accepts incoming TCP connections and spawns an async task for each one.
//! Blocking dicom-ul I/O inside each task is wrapped in `block_in_place`.

use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::{
    config::Config,
    dicomweb::{qido::QidoClient, wado::WadoClient, stow::StowClient},
};
use super::handler::{handle_connection, reject_connection};

/// Run the DICOM SCP.  Returns when the listener fails or a shutdown is requested.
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

    info!("DICOMWeb base URL: {}", config.dicomweb.base_url);

    let config = Arc::new(config);
    let qido = Arc::new(QidoClient::new(&config.dicomweb));
    let wado = Arc::new(WadoClient::new(&config.dicomweb));
    let stow = Arc::new(StowClient::new(&config.dicomweb));
    let semaphore = Arc::new(Semaphore::new(config.scp.max_associations));

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer_addr)) => {
                        info!(peer = %peer_addr, "New connection");

                        // dicom-ul requires a blocking std::net::TcpStream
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
                        let qido = Arc::clone(&qido);
                        let wado = Arc::clone(&wado);
                        let stow = Arc::clone(&stow);

                        // Each connection is an async task; blocking dicom-ul calls
                        // inside handle_connection use block_in_place.
                        // The permit is held for the lifetime of the task and released on drop.
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) =
                                handle_connection(std_stream, &config, &qido, &wado, &stow).await
                            {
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
