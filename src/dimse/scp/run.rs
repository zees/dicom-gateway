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
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::{self, JoinError, JoinSet};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::{
    backend::Backend,
    limits::PeerLimiter,
    config::Config,
    frontend_tls::{self, FrontendListener, ServerTls},
    pipeline::PipelineRegistry,
    shutdown::{sleep_until_or_never, PROGRESS_EVERY},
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
    shutdown: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Cannot bind DICOM SCP to {}", bind_addr))?;
    serve(listener, config, backend, shutdown, gateway).await
}

/// Accept associations on `listener` until `shutdown` is set, then stop
/// accepting and wait for every association already admitted to end.
///
/// The wait is what lets a config-change restart (and the service's SCM
/// restart) happen without cutting a transfer short: each open association
/// ends the way it would have without a shutdown, by the peer's release or
/// abort, or by the idle timeout if the peer goes silent.
async fn serve(
    listener: TcpListener,
    config: Config,
    backend: Arc<Backend>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    let bind_addr = listener
        .local_addr()
        .map_or_else(|_| format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port), |a| a.to_string());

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

    // Every admitted association, so shutdown can wait for them. Finished
    // ones are reaped in the loop below, so the set holds only open ones.
    let mut associations = Associations::default();
    let wait_limit = config.frontend.scp.shutdown_wait_limit();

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
                        // The same bound on writes, for a peer that stops reading
                        // (an A-ASSOCIATE-RJ to a refused caller included).
                        if let Some(idle) = idle_timeout
                            && let Err(e) = std_stream.set_read_timeout(Some(idle))
                                .and_then(|()| std_stream.set_write_timeout(Some(idle))) {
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
                        // A second handle on the socket, so shutdown can close an
                        // association still open when the wait limit is reached.
                        let closer = std_stream.try_clone()
                            .inspect_err(|e| warn!(peer = %peer_addr, error = %e,
                                "Cannot keep a handle to close this association at the shutdown wait limit"))
                            .ok();

                        associations.spawn(closer, async move {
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
            Some(ended) = associations.set.join_next_with_id(), if !associations.set.is_empty() => {
                associations.reap(ended);
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("SCP received shutdown signal");
                    break;
                }
            }
        }
    }

    // Closed first, so nothing new is admitted while the open ones finish.
    drop(listener);
    // One limit for the whole wait, associations and pipeline work together.
    let deadline = gateway.shutdown.begin(wait_limit);
    drain(&mut associations, PROGRESS_EVERY, deadline).await;
    // Then what the associations started that outlives them: close hooks and
    // the instances pipelines emitted. Their senders were told it succeeded.
    wait_for_pipelines(&pipelines, PROGRESS_EVERY, deadline).await;

    info!("DICOM SCP stopped");
    Ok(())
}

/// How long closed associations get to end once their sockets are shut down
/// at the wait limit. A handler blocked on something other than its socket
/// (a backend call, say) is then left to the process exit.
const AFTER_CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The open associations: their handler tasks, and a second handle on each
/// one's socket so shutdown can close it.
#[derive(Default)]
struct Associations {
    set: JoinSet<()>,
    sockets: HashMap<task::Id, std::net::TcpStream>,
}

impl Associations {
    fn spawn(&mut self, socket: Option<std::net::TcpStream>, handler: impl Future<Output = ()> + Send + 'static) {
        let id = self.set.spawn(handler).id();
        if let Some(socket) = socket {
            self.sockets.insert(id, socket);
        }
    }

    fn len(&self) -> usize {
        self.set.len()
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Forget an ended association. A handler that returned has already
    /// logged its own error; only a panic or a cancellation is left to report.
    fn reap(&mut self, ended: Result<(task::Id, ()), JoinError>) {
        let id = match ended {
            Ok((id, ())) => id,
            Err(e) => {
                error!(error = %e, "Association handler did not finish normally");
                e.id()
            }
        };
        self.sockets.remove(&id);
    }

    /// Shut down the socket of every association still open. The read or write
    /// its handler is blocked in, or its next one, fails, and it aborts the
    /// association and returns.
    fn close_all(&mut self) {
        for socket in self.sockets.values() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
            #[cfg(windows)]
            cancel_blocked_io(socket);
        }
    }
}

/// End the read or write another thread is blocked in on `socket`. On Windows
/// `shutdown` affects only calls made after it; one already waiting stays
/// blocked until the peer acts. Call it after `shutdown`, so the thread cannot
/// block again.
#[cfg(windows)]
fn cancel_blocked_io(socket: &std::net::TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::{Foundation::ERROR_NOT_FOUND, System::IO::CancelIoEx};
    // SAFETY: the handle is open for as long as `socket` is borrowed, and a
    // null OVERLAPPED asks for all of its pending I/O.
    let cancelled = unsafe { CancelIoEx(socket.as_raw_socket() as _, std::ptr::null()) };
    if cancelled == 0 {
        let e = std::io::Error::last_os_error();
        // Nothing was pending: the handler is not blocked on its socket.
        if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            warn!(error = %e, "Cannot cancel the pending I/O of an association at the shutdown wait limit");
        }
    }
}

/// Wait until every association has ended, saying how many remain every
/// `progress_every`. An active transfer is allowed to finish and a silent
/// peer is ended by the idle timeout. At `deadline`, if there is one, the
/// associations still open are closed.
async fn drain(associations: &mut Associations, progress_every: Duration, deadline: Option<Instant>) {
    if associations.is_empty() {
        return;
    }
    info!(
        open = associations.len(),
        wait_limit_secs = ?deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs()),
        "SCP no longer accepting; waiting for open associations to finish"
    );
    let mut progress = tokio::time::interval_at(Instant::now() + progress_every, progress_every);
    let mut limit = deadline;
    while !associations.is_empty() {
        tokio::select! {
            Some(ended) = associations.set.join_next_with_id() => associations.reap(ended),
            _ = progress.tick() => {
                info!(open = associations.len(), "Still waiting for open associations to finish");
            }
            () = sleep_until_or_never(limit) => {
                if deadline == limit {
                    warn!(open = associations.len(),
                          "Shutdown wait limit reached (shutdown_wait_limit_secs); closing the associations still open");
                    associations.close_all();
                    limit = Some(Instant::now() + AFTER_CLOSE_GRACE);
                } else {
                    warn!(open = associations.len(),
                          "Associations still running after their sockets were closed; not waiting for them");
                    return;
                }
            }
        }
    }
    info!("All open associations have finished");
}

/// Wait until no pipeline has a close hook running or an emitted instance not
/// yet stored, saying how much remains every `progress_every`, or until
/// `deadline`.
async fn wait_for_pipelines(pipelines: &PipelineRegistry, progress_every: Duration, deadline: Option<Instant>) {
    if pipelines.pending() == 0 {
        return;
    }
    info!(pending = pipelines.pending(), "Waiting for pipeline close hooks and emitted instances");
    let idle = pipelines.wait_idle();
    tokio::pin!(idle);
    let mut progress = tokio::time::interval_at(Instant::now() + progress_every, progress_every);
    loop {
        tokio::select! {
            () = &mut idle => break,
            _ = progress.tick() => {
                info!(pending = pipelines.pending(), "Still waiting for pipeline work to finish");
            }
            () = sleep_until_or_never(deadline) => {
                warn!(pending = pipelines.pending(),
                      "Shutdown wait limit reached (shutdown_wait_limit_secs); not waiting for the rest of the pipeline work");
                return;
            }
        }
    }
    info!("Pipeline work has finished");
}

#[cfg(test)]
mod tests;
