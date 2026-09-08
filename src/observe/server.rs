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
//! Observe endpoint listener.
//!
//! Failure to bind is logged and otherwise ignored: a gateway must never refuse
//! to serve DICOM because observation is unavailable.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::watch,
};
use tracing::{debug, info, warn};

use dicom_gateway::{
    observe_client::{Request, Response, SubscriptionDto},
    snapshot::{Hello, PROTOCOL_VERSION},
};

use crate::tui::{wire, GatewayState};

#[derive(Debug, Clone)]
pub struct ObserveOptions {
    pub instance: String,
    /// Permit state-changing commands (deleting FHIR subscriptions).
    pub allow_control: bool,
    /// Principal admitted to the endpoint besides the account the instance
    /// runs as: a group granted read access to the socket on unix (mode 0640
    /// instead of 0600), and an account, group or SID added to the pipe's DACL
    /// on Windows.  `None` leaves the endpoint owner-only.
    pub observer: Option<String>,
}

/// Start the endpoint listener.  Runs until `stop_rx` signals shutdown.
pub fn spawn(
    endpoint: PathBuf,
    opts: ObserveOptions,
    gateway: Arc<GatewayState>,
    stop_rx: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        if let Err(e) = serve(endpoint.clone(), opts, gateway, stop_rx).await {
            warn!(
                endpoint = %endpoint.display(),
                error = %e,
                "Observe endpoint unavailable — the gateway keeps running"
            );
        }
    });
}

fn started_unix() -> u64 {
    // Captured on first use; close enough to process start for an uptime display.
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    })
}

// ── Connection handling (platform independent) ────────────────────────────────

async fn handle_connection<S>(
    stream: S,
    opts: Arc<ObserveOptions>,
    gateway: Arc<GatewayState>,
) -> std::io::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<Request>(&line) {
            Ok(req) => dispatch(req, &opts, &gateway),
            Err(e) => Response::error(format!("malformed request: {e}")),
        };

        let mut payload = serde_json::to_vec(&response)
            .unwrap_or_else(|e| {
                serde_json::to_vec(&Response::error(format!("cannot encode response: {e}")))
                    .expect("error response is always encodable")
            });
        payload.push(b'\n');
        writer.write_all(&payload).await?;
        writer.flush().await?;
    }

    Ok(())
}

fn dispatch(req: Request, opts: &ObserveOptions, gateway: &Arc<GatewayState>) -> Response {
    match req {
        Request::Hello { proto } => {
            if proto != PROTOCOL_VERSION {
                return Response::error(format!(
                    "protocol mismatch: this service speaks v{PROTOCOL_VERSION}, client speaks v{proto} \
                     — client and service must be the same build"
                ));
            }
            Response::Hello(Box::new(Hello {
                proto: PROTOCOL_VERSION,
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                started_unix: started_unix(),
                instance: opts.instance.clone(),
                allow_control: opts.allow_control,
                cfg: wire::config_to_dto(&gateway.cfg),
            }))
        }

        Request::Poll { since_log_seq, since_xfer_seq } => Response::Snapshot(Box::new(
            wire::capture(gateway, since_log_seq, since_xfer_seq),
        )),

        Request::ListSubscriptions => match gateway.archive_store.get() {
            None => Response::error("archive backend not configured"),
            Some(store) => match store.list_subscriptions() {
                Ok(rows) => Response::Subscriptions {
                    items: rows
                        .into_iter()
                        .map(|r| SubscriptionDto {
                            id: r.id,
                            status: r.status,
                            criteria: r.criteria,
                            reason: r.reason,
                            endpoint: r.endpoint,
                            payload_type: r.payload_type,
                            headers: r.headers,
                            created_at: r.created_at,
                            error_message: r.error_message,
                        })
                        .collect(),
                },
                Err(e) => Response::error(format!("cannot list subscriptions: {e}")),
            },
        },

        Request::DeleteSubscription { id } => {
            if !opts.allow_control {
                return Response::error(
                    "endpoint is read-only — set [observe] allow_control = true to permit deletion",
                );
            }
            match gateway.archive_store.get() {
                None => Response::error("archive backend not configured"),
                Some(store) => match store.delete_subscription(&id) {
                    Ok(true) => Response::Ok,
                    Ok(false) => Response::error(format!("no such subscription: {id}")),
                    Err(e) => Response::error(format!("cannot delete subscription: {e}")),
                },
            }
        }
    }
}

// ── Unix domain socket ────────────────────────────────────────────────────────

#[cfg(unix)]
async fn serve(
    endpoint: PathBuf,
    opts: ObserveOptions,
    gateway: Arc<GatewayState>,
    mut stop_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use anyhow::anyhow;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use tokio::net::UnixListener;

    // A socket left behind by a crashed process would make bind() fail with
    // EADDRINUSE even though nothing is listening.
    if endpoint.exists() {
        if std::os::unix::net::UnixStream::connect(&endpoint).is_ok() {
            return Err(anyhow!(
                "another process is already listening on {}",
                endpoint.display()
            ));
        }
        let _ = std::fs::remove_file(&endpoint);
    }

    if let Some(parent) = endpoint.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let listener = UnixListener::bind(&endpoint)
        .map_err(|e| anyhow!("cannot bind {}: {e}", endpoint.display()))?;

    // Restrict before announcing: between bind() and chmod() the socket carries
    // the process umask, so narrow it immediately.
    let mode = if opts.observer.is_some() { 0o640 } else { 0o600 };
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(mode))?;
    if let Some(group) = &opts.observer {
        let status = std::process::Command::new("chgrp")
            .arg(group)
            .arg(&endpoint)
            .status();
        match status {
            Ok(s) if s.success() => {}
            _ => warn!(group = %group, "Cannot set observe socket group; leaving it owner-only"),
        }
    }

    let owner_uid = std::fs::metadata(&endpoint).map(|m| m.uid()).ok();

    info!(endpoint = %endpoint.display(), "Observe endpoint listening");

    let opts = Arc::new(opts);
    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() { break; }
            }
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(v) => v,
                    Err(e) => { warn!(error = %e, "Observe accept failed"); continue; }
                };

                // Defence in depth behind the 0600 socket mode: refuse a peer
                // that is neither the owner nor root, even if the filesystem
                // permissions were relaxed underneath us.
                if let (Some(owner), Ok(cred)) = (owner_uid, stream.peer_cred()) {
                    let peer = cred.uid();
                    let group_shared = opts.observer.is_some();
                    if peer != owner && peer != 0 && !group_shared {
                        debug!(peer_uid = peer, "Rejected observe connection from another user");
                        continue;
                    }
                }

                let opts = Arc::clone(&opts);
                let gateway = Arc::clone(&gateway);
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, opts, gateway).await {
                        debug!(error = %e, "Observe connection ended");
                    }
                });
            }
        }
    }

    let _ = std::fs::remove_file(&endpoint);
    info!("Observe endpoint stopped");
    Ok(())
}

// ── Windows named pipe ────────────────────────────────────────────────────────

#[cfg(windows)]
async fn serve(
    endpoint: PathBuf,
    opts: ObserveOptions,
    gateway: Arc<GatewayState>,
    mut stop_rx: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use anyhow::anyhow;
    use tokio::net::windows::named_pipe::ServerOptions;

    let name = endpoint.to_string_lossy().into_owned();

    // A service runs as LocalSystem, so without this ACE the pipe is closed to
    // the operator who deployed the instance.  A name that will not resolve is
    // worth a warning rather than the endpoint: an owner-only pipe still serves
    // an elevated `attach`, while no pipe at all serves nobody.
    let observer = opts.observer.as_deref().and_then(|account| {
        match super::security::resolve_sid(account) {
            Ok(sid) => Some(sid),
            Err(e) => {
                warn!(
                    account,
                    error = %e,
                    "Cannot admit this account to the observe endpoint; leaving it owner-only"
                );
                None
            }
        }
    });
    let sd = super::security::PipeSecurity::new(observer.as_deref())?;

    info!(endpoint = %name, observer = observer.as_deref(), "Observe endpoint listening");

    let opts = Arc::new(opts);
    let mut server = unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(&name, sd.attributes_ptr())
    }
    .map_err(|e| anyhow!("cannot create named pipe {name}: {e}"))?;

    loop {
        tokio::select! {
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() { break; }
            }
            connected = server.connect() => {
                if let Err(e) = connected {
                    warn!(error = %e, "Observe pipe connect failed");
                    continue;
                }

                // Hand the connected instance to the task and immediately
                // stand up the next one, so there is always an instance
                // waiting for the next client.
                let stream = server;
                server = unsafe {
                    ServerOptions::new()
                        .reject_remote_clients(true)
                        .create_with_security_attributes_raw(&name, sd.attributes_ptr())
                }
                .map_err(|e| anyhow!("cannot create named pipe instance: {e}"))?;

                let opts = Arc::clone(&opts);
                let gateway = Arc::clone(&gateway);
                tokio::spawn(async move {
                    if let Err(e) = handle_connection(stream, opts, gateway).await {
                        debug!(error = %e, "Observe connection ended");
                    }
                });
            }
        }
    }

    info!("Observe endpoint stopped");
    Ok(())
}
