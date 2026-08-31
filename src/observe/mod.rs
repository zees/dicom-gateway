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
//! Local observation endpoint.
//!
//! A running instance exposes its live [`GatewayState`] over a unix domain
//! socket (or a Windows named pipe) so that `dicom-gateway attach` can render
//! the existing TUI against a service, and the tray application can show live
//! counters per instance.
//!
//! This is deliberately **not** a debug port: the payload carries transfer
//! metadata (study/series/SOP UIDs, peer AE titles), so the endpoint is
//! restricted to the owning user and is read-only unless
//! `[observe] allow_control` is set.

mod server;
#[cfg(windows)]
mod security;

pub use server::{spawn, ObserveOptions};

use dicom_gateway::observe_client::Client;

use std::path::{Path, PathBuf};

use crate::config::Config;

/// Endpoint an instance publishes on, unless `[observe] socket` overrides it.
///
/// Derived from the config file so the tray application can find it without
/// asking the service anything.  On unix it sits in the deployment folder next
/// to the config; Windows named pipes live in their own namespace.
pub fn default_socket(config: &Config, config_path: &Path) -> PathBuf {
    if let Some(explicit) = &config.observe.socket {
        return explicit.clone();
    }
    socket_for(config_path)
}

/// Principal admitted to the endpoint besides the account the instance runs as.
///
/// `[observe] group` when it is set.  On Windows it otherwise defaults to the
/// owner of the configuration file, because the SCM runs every service as
/// LocalSystem: without that default, the operator's tray — which never
/// elevates — could not reach the endpoint of the instance it manages, and the
/// pipe's own `OW` ace would resolve to LocalSystem rather than to them.  Unix
/// needs no such default, where a user-scope service already runs as the
/// operator and the socket is theirs.
pub fn observer(config: &Config, config_path: &Path) -> Option<String> {
    if let Some(explicit) = &config.observe.group {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return Some(explicit.to_string());
        }
    }

    #[cfg(windows)]
    {
        match security::owner_sid(config_path) {
            Ok(sid) => Some(sid),
            Err(e) => {
                tracing::warn!(
                    config = %config_path.display(),
                    error = %e,
                    "Cannot read the configuration's owner; the observe endpoint stays owner-only"
                );
                None
            }
        }
    }
    #[cfg(unix)]
    {
        let _ = config_path;
        None
    }
}

/// Endpoint for a config path, without needing the parsed config.
///
/// Delegates to the library so the tray application, which has to find the same
/// socket without linking the gateway, cannot drift from this.
pub fn socket_for(config_path: &Path) -> PathBuf {
    dicom_gateway::instance::observe_socket(config_path)
}

/// Fetch one snapshot and print it as JSON — a scriptable health probe that
/// needs none of the TUI machinery.
pub fn print_snapshot(endpoint: &Path) -> anyhow::Result<()> {
    let mut client = Client::connect(endpoint)?;
    let hello = client.hello()?;
    let snapshot = client.poll(0, 0)?;

    let combined = serde_json::json!({
        "hello": hello,
        "snapshot": snapshot,
    });
    println!("{}", serde_json::to_string_pretty(&combined)?);
    Ok(())
}
