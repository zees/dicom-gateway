//! DICOM SCP TCP listener.
//!
//! Accepts incoming TCP connections and spawns a blocking task for each one.

use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::{error, info};

use crate::{config::Config, handler::handle_connection, qido::QidoClient};

/// Run the DICOM SCP.  Returns when the listener fails or a shutdown is requested.
pub async fn run(
    config: Config,
    qido: QidoClient,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.scp.host, config.scp.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Cannot bind DICOM SCP to {}", bind_addr))?;

    info!(
        address = %bind_addr,
        ae_title = %config.scp.ae_title,
        "DICOM SCP listening"
    );

    let config = Arc::new(config);
    let qido = Arc::new(qido);

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer_addr)) => {
                        info!(peer = %peer_addr, "New connection");

                        // Convert to a synchronous TcpStream required by dicom-ul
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

                        let config = Arc::clone(&config);
                        let qido = Arc::clone(&qido);

                        // Each connection runs in its own blocking thread
                        tokio::spawn(async move {
                            match tokio::task::spawn_blocking(move || {
                                handle_connection(std_stream, &config, &qido)
                            })
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => {
                                    error!(peer = %peer_addr, error = %e, "Connection handler error")
                                }
                                Err(e) => {
                                    error!(peer = %peer_addr, error = %e, "Connection handler panicked")
                                }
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
