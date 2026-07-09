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
//! DICOM SCP TCP listener.

use anyhow::{anyhow, Context, Result};
use std::io::BufReader;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::{
    backend::Backend,
    config::Config,
    tui::GatewayState,
};
use super::handler::{handle_connection, reject_connection};

pub async fn run(
    config: Config,
    backend: Arc<Backend>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Cannot bind DICOM SCP to {}", bind_addr))?;

    // Build TLS config once, shared across all accepted connections.
    let tls_config = if config.frontend.dimse_tls_enabled() {
        match (&config.frontend.tls_cert, &config.frontend.tls_key) {
            (Some(cert), Some(key)) => {
                let cfg = build_server_tls(cert, key, config.frontend.tls_protocol_versions())?;
                info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening (TLS)");
                Some(Arc::new(cfg))
            }
            _ => {
                warn!(
                    address = %bind_addr,
                    "DIMSE frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to plain TCP"
                );
                info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
                None
            }
        }
    } else {
        info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
        None
    };
    let config = Arc::new(config);
    let semaphore = Arc::new(Semaphore::new(config.frontend.scp.max_associations));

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
                                    max = config.frontend.scp.max_associations,
                                    "Max associations reached, sending A-ASSOCIATE-RJ"
                                );
                                tokio::task::spawn_blocking(move || reject_connection(std_stream));
                                continue;
                            }
                        };

                        let config = Arc::clone(&config);
                        let backend = Arc::clone(&backend);
                        let tls = tls_config.clone();
                        let guard = gateway.register_scp_assoc(peer_addr.to_string());

                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = handle_connection(std_stream, &config, &backend, tls, guard).await {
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

fn build_server_tls(
    cert_path: &std::path::Path,
    key_path: &std::path::Path,
    protocol_versions: &'static [&'static rustls::SupportedProtocolVersion],
) -> Result<rustls::ServerConfig> {
    let cert_pem = std::fs::read(cert_path)
        .with_context(|| format!("Cannot read TLS certificate {}", cert_path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(cert_pem.as_slice()))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| "Invalid TLS certificate")?;

    let key_pem = std::fs::read(key_path)
        .with_context(|| format!("Cannot read TLS private key {}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_slice()))
        .context("Cannot parse TLS private key")?
        .ok_or_else(|| anyhow!("No private key found in {}", key_path.display()))?;

    rustls::ServerConfig::builder_with_protocol_versions(protocol_versions)
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("Invalid TLS certificate or key")
}
