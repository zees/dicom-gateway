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

use anyhow::{Context, Result};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::{
    backend::Backend,
    limits::PeerLimiter,
    config::Config,
    frontend_tls::{self, FrontendListener, ServerTls},
    pipeline::PipelineRegistry,
    tui::GatewayState,
};
use super::handler::{handle_connection, reject_connection, Admission};

/// Turn a connection away at the association limit and record it, so refusals
/// show up in the Performance tab and not only in the log.
fn refuse(
    stream: std::net::TcpStream,
    peer_addr: std::net::SocketAddr,
    gateway: &Arc<GatewayState>,
    backend: &Backend,
) {
    let meter = crate::perf::AssocMeter::start(
        Arc::clone(&gateway.perf),
        gateway.refused_scp_assoc_id(),
        peer_addr.to_string(),
        backend.label(),
    );
    tokio::task::spawn_blocking(move || reject_connection(stream, meter));
}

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
    let tls_config = match frontend_tls::for_listener(&config.frontend, FrontendListener::Dimse)? {
        ServerTls::Enabled { config: tls, client_auth } => {
            info!(
                address = %bind_addr,
                ae_title = %config.frontend.scp.ae_title,
                client_auth = client_auth.as_str(),
                "DICOM SCP listening (TLS)"
            );
            Some(tls)
        }
        ServerTls::MaterialMissing => {
            warn!(
                address = %bind_addr,
                "DIMSE frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to plain TCP"
            );
            info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
            None
        }
        ServerTls::Disabled => {
            info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
            None
        }
    };
    // Compiled before the first association, so a script that does not
    // compile stops the SCP rather than surfacing at the first instance.
    let pipelines = Arc::new(PipelineRegistry::build(
        &config.frontend.scp,
        Arc::clone(&backend),
        Arc::clone(&gateway),
    )?);
    let config = Arc::new(config);
    let semaphore = Arc::new(Semaphore::new(config.frontend.scp.max_associations));
    // Second, per-source-IP cap: the global semaphore bounds the process but
    // lets one caller take every slot, so a noisy AE could lock out all others.
    let peers = PeerLimiter::new(config.frontend.scp.peer_cap());
    let idle_timeout = config.frontend.scp.idle_timeout();
    info!(
        max_associations = config.frontend.scp.max_associations,
        per_peer = ?config.frontend.scp.peer_cap(),
        idle_timeout_secs = config.frontend.scp.idle_timeout_secs,
        "SCP admission limits"
    );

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
                        // Before TLS, if any: the TLS stream writes through this socket.
                        crate::dimse::disable_nagle(&std_stream);
                        // Inactivity guard. A read timeout only fires while the
                        // gateway is actually waiting for peer data, so it never
                        // interrupts an active transfer — but it does reclaim the
                        // association slot from a peer that connects and goes
                        // silent, or that never sends A-ASSOCIATE-RQ at all.
                        if let Some(idle) = idle_timeout
                            && let Err(e) = std_stream.set_read_timeout(Some(idle)) {
                                warn!(peer = %peer_addr, error = %e,
                                      "Failed to set association idle timeout");
                            }

                        // Per-peer cap first: rejecting the over-eager caller here
                        // is what keeps slots available for everyone else.
                        let peer_slot = match peers.try_admit(peer_addr.ip()) {
                            Some(slot) => slot,
                            None => {
                                warn!(
                                    peer = %peer_addr,
                                    cap_now = peers.current_cap_for(peer_addr.ip()),
                                    "Per-peer association limit reached, sending A-ASSOCIATE-RJ"
                                );
                                refuse(std_stream, peer_addr, &gateway, &backend);
                                continue;
                            }
                        };

                        let permit = match Arc::clone(&semaphore).try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                warn!(
                                    peer = %peer_addr,
                                    max = config.frontend.scp.max_associations,
                                    "Max associations reached, sending A-ASSOCIATE-RJ"
                                );
                                refuse(std_stream, peer_addr, &gateway, &backend);
                                continue;
                            }
                        };

                        let config = Arc::clone(&config);
                        let backend = Arc::clone(&backend);
                        let pipelines = Arc::clone(&pipelines);
                        let tls = tls_config.clone();
                        let guard = gateway.register_scp_assoc(peer_addr.to_string());
                        let admission = Admission::new(permit, peer_slot);

                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(std_stream, &config, &backend, tls, &pipelines, guard, admission).await {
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
