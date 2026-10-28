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
//! Browser observation UI.
//!
//! A running instance serves its own live state as HTML over `[admin]
//! bind_addr`, so an operator watches a gateway in a browser instead of in a
//! terminal.  The page is fed by the *same* [`Snapshot`] the observe endpoint
//! sends the TUI — `crate::tui::wire` is the single adapter from the live
//! [`GatewayState`], so the two views cannot drift apart.
//!
//! Unlike the observe endpoint, this listener runs in-process and reads the
//! state directly: there is no socket between the page and the gateway.
//!
//! [`Snapshot`]: dicom_gateway::snapshot::Snapshot
//! [`GatewayState`]: crate::tui::GatewayState

mod audit_routes;
pub mod auth;
mod clients_page;
mod clients_routes;
mod patients_routes;
mod config_page;
mod config_routes;
mod form;
mod http_request_routes;
mod log_file_routes;
pub mod passwd;
mod server;
mod assoc_routes;
mod sop_class_routes;
mod token_routes;

pub use server::{spawn, AdminOptions};

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{anyhow, Result};
use tracing::error;

use crate::config::{Config, FrontendClientAuthMode};

/// Resolve `[admin]` into listener options, or `None` when the UI must not run.
///
/// Every reason to refuse is logged here and returns `None`: the gateway keeps
/// serving DICOM regardless of what is wrong with the UI configuration.
pub fn prepare(config: &Config, config_path: &Path) -> Option<AdminOptions> {
    if !config.admin.enabled {
        return None;
    }

    if let Some(reason) = config.admin.listen_refusal() {
        error!("Admin UI not started — {reason}");
        return None;
    }

    let addr = match config.admin.socket_addr() {
        Ok(addr) => addr,
        Err(e) => {
            error!(error = %e, "Admin UI not started");
            return None;
        }
    };

    let tls = match tls_config(config, config_path) {
        Ok(tls) => tls,
        Err(e) => {
            error!(error = %e, "Admin UI not started — TLS material unusable");
            return None;
        }
    };

    Some(AdminOptions {
        instance: crate::config::instance_name(config_path),
        name: config.display_name(),
        addr,
        scheme: config.admin.scheme(),
        tls,
        client_auth_required: config.admin.require_client_cert,
        // The read-only default of the observe endpoint governs the browser
        // too: one flag decides whether *any* observer may change something,
        // rather than two that can disagree.
        allow_control: config.observe.allow_control,
        accounts: auth::Account::from_config(&config.admin.users),
        session_ttl: Duration::from_secs(config.admin.session_ttl_minutes.max(1) * 60),
        config_path: config_path.to_path_buf(),
        allow_config_write: config.admin.allow_config_write,
        allow_token_api: config.admin.allow_token_api,
        browse_roots: browse_roots(config, config_path),
        allow_patient_edit: config.archive.as_ref().is_some_and(|a| a.allow_patient_edit),
        log_dir: config.log.dir.clone(),
        log_file: config.log.file,
        archive_browser: config.archive_browser().and_then(|a| a.browser_socket_addr().ok()),
        audit_readers: config
            .admin
            .users
            .iter()
            .filter(|u| u.audit_reader && !u.password_hash.trim().is_empty())
            .map(|u| u.name.trim().to_string())
            .collect(),
        audit_readers_only: config.atna.enforce,
    })
}

/// Directories the path picker may list.
///
/// Exactly the folders this instance already works in — its own, its logs and
/// its archive. A picker rooted anywhere wider would turn an admin session into
/// a filesystem reader.
fn browse_roots(config: &Config, config_path: &Path) -> Vec<std::path::PathBuf> {
    let mut roots = Vec::new();

    if let Some(dir) = config_path.parent() {
        roots.push(dir.to_path_buf());
    }
    if let Some(dir) = &config.log.dir {
        roots.push(dir.clone());
    }
    if let Some(archive) = &config.archive {
        roots.push(archive.dir.clone());
    }
    // Where the pipelines' scripts and files are, wherever they live.
    for pipeline in &config.frontend.scp.pipelines {
        if let Some(dir) = pipeline.script.parent() {
            roots.push(dir.to_path_buf());
        }
        if let Some(dir) = &pipeline.files {
            roots.push(dir.clone());
        }
    }

    // Canonicalised so the picker compares like with like; an entry that does
    // not exist yet is simply not a root.
    roots
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .fold(Vec::new(), |mut acc, p| {
            if !acc.contains(&p) {
                acc.push(p);
            }
            acc
        })
}

/// Server TLS for the admin listener, from `[admin]` material alone.
///
/// The frontend's certificate is deliberately never borrowed here: inheriting
/// it would mean that merely enabling the UI on a TLS-configured instance
/// silently produced an HTTPS listener, leaving the operator to guess the
/// scheme — and a browser sent to the wrong one is answered with a TLS alert
/// that renders as line noise.
fn tls_config(config: &Config, config_path: &Path) -> Result<Option<Arc<rustls::ServerConfig>>> {
    let admin = &config.admin;

    let Some((cert, key)) = admin.tls_material() else {
        if admin.require_client_cert {
            return Err(anyhow!(
                "[admin] require_client_cert needs a certificate: set admin.tls_cert \
                 and admin.tls_key"
            ));
        }
        return Ok(None);
    };

    let client_auth = if admin.require_client_cert {
        FrontendClientAuthMode::Required
    } else {
        FrontendClientAuthMode::Off
    };

    let client_ca = if admin.require_client_cert {
        Some(admin_client_ca(config, config_path)?)
    } else {
        None
    };

    let server_config = crate::frontend_tls::build_server_tls(
        cert,
        key,
        admin.tls_version_mode.protocol_versions(),
        client_auth,
        client_ca.as_deref(),
        None,
    )?;

    Ok(Some(Arc::new(server_config)))
}

/// The CA bundle operator certificates are verified against.
///
/// `[admin] tls_client_ca`, else the frontend's — unless that is the gateway
/// CA or the bundle holding it. Those also trust every onboarded client, and a
/// certificate issued to a modality must not open this UI.
fn admin_client_ca(config: &Config, config_path: &Path) -> Result<std::path::PathBuf> {
    if let Some(ca) = &config.admin.tls_client_ca {
        return Ok(ca.clone());
    }
    let pki = dicom_gateway::pki::PkiPaths::of(config_path, &to_lib_pki(&config.pki));
    match &config.frontend.tls_client_ca {
        Some(ca) if pki.holds_gateway_ca(ca) => Err(anyhow!(
            "[admin] require_client_cert: [frontend] tls_client_ca {} trusts the gateway CA, \
             which issues client certificates; set [admin] tls_client_ca to the CA of the \
             operators' certificates",
            ca.display()
        )),
        Some(ca) => Ok(ca.clone()),
        None => Err(anyhow!(
            "[admin] require_client_cert needs a CA to verify against: set admin.tls_client_ca"
        )),
    }
}

/// The binary's own copy of `[pki]`, as the library's type.
fn to_lib_pki(pki: &crate::config::PkiConfig) -> dicom_gateway::config::PkiConfig {
    dicom_gateway::config::PkiConfig {
        ca_cert: pki.ca_cert.clone(),
        ca_key: pki.ca_key.clone(),
        crl: pki.crl.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(text: &str, dir: &Path) -> (Config, std::path::PathBuf) {
        let path = dir.join("gw.toml");
        std::fs::write(&path, text).unwrap();
        (crate::config::parse_file(&path).unwrap(), path)
    }

    /// Once the frontend trusts the gateway CA, the admin UI must not fall
    /// back to it: a modality's certificate would open the admin UI.
    #[test]
    fn the_admin_ui_never_verifies_operators_against_the_gateway_ca() {
        let dir = tempfile::tempdir().unwrap();
        for frontend_ca in ["pki/gw/ca.pem", "pki/gw/client-ca-bundle.pem"] {
            let (cfg, path) = config(
                &format!("[frontend]\ntls_client_ca = \"{frontend_ca}\"\n[admin]\nrequire_client_cert = true\n"),
                dir.path(),
            );
            let err = admin_client_ca(&cfg, &path).unwrap_err().to_string();
            assert!(err.contains("trusts the gateway CA"), "{err}");
        }

        let (cfg, path) = config(
            "[frontend]\ntls_client_ca = \"pki/gw/ca.pem\"\n[admin]\nrequire_client_cert = true\ntls_client_ca = \"ops.pem\"\n",
            dir.path(),
        );
        assert_eq!(admin_client_ca(&cfg, &path).unwrap(), dir.path().join("ops.pem"));

        // An operator's own frontend CA is still the fallback, as before.
        let (cfg, path) = config("[frontend]\ntls_client_ca = \"ops.pem\"\n", dir.path());
        assert_eq!(admin_client_ca(&cfg, &path).unwrap(), dir.path().join("ops.pem"));
    }
}
