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
//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod auth;
pub mod delete;
pub mod http;
pub mod qido;
pub mod send;
pub mod stow;
pub mod wado;

use std::{io::BufReader, net::SocketAddr, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use anyhow::{Context, Result};
use axum::{extract::State, middleware, response::Response, routing::{get, options, post}, Router};
use axum_server::tls_rustls::RustlsConfig;
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

use crate::{app_state::AppState, config::{DicomWebFrontendConfig, FrontendConfig}};

#[derive(Clone)]
struct InFlightHttpRequest {
    inner: Arc<InFlightHttpRequestInner>,
}

struct InFlightHttpRequestInner {
    gateway: Arc<crate::tui::GatewayState>,
    finished: AtomicBool,
}

impl Drop for InFlightHttpRequest {
    fn drop(&mut self) {
        if !self.inner.finished.swap(true, Ordering::AcqRel) {
            self.inner.gateway.dec_http();
        }
    }
}

async fn track_http_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    state.gateway.inc_http();
    let mut response = next.run(request).await;
    response.extensions_mut().insert(InFlightHttpRequest {
        inner: Arc::new(InFlightHttpRequestInner {
            gateway: Arc::clone(&state.gateway),
            finished: AtomicBool::new(false),
        }),
    });
    response
}

fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/dicomweb".to_string();
    }

    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };

    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    normalized
}

pub fn build_router(
    state: Arc<AppState>,
    mount_path: &str,
    fhir_path: Option<&str>,
) -> Router {
    let mount_path = normalize_mount_path(mount_path);

    let dicomweb_routes = Router::new()
        // ── Capabilities (PS3.18 §8.9) ───────────────────────────────────────
        .route("/", options(http::handlers::options_service_root))
        // ── QIDO-RS (PS3.18 §6.7) / STOW-RS (PS3.18 §6.6) ──────────────────
        .route("/studies",
            get(qido::handlers::search_studies)
            .post(stow::handlers::store_instances)
            .options(http::handlers::options_studies))
        .route("/studies/{study_uid}/series",
            get(qido::handlers::search_series)
            .options(http::handlers::options_series))
        .route("/studies/{study_uid}/series/{series_uid}/instances",
            get(qido::handlers::search_instances)
            .options(http::handlers::options_instances))
        // ── WADO-RS (PS3.18 §6.5) + non-standard DELETE (archive only) ──────
        .route("/studies/{study_uid}",
            get(wado::handlers::retrieve_study)
            .delete(delete::handlers::delete_study)
            .options(http::handlers::options_study))
        .route("/studies/{study_uid}/series/{series_uid}",
            get(wado::handlers::retrieve_series)
            .delete(delete::handlers::delete_series)
            .options(http::handlers::options_series_uid))
        .route("/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}",
            get(wado::handlers::retrieve_instance)
            .delete(delete::handlers::delete_instance)
            .options(http::handlers::options_instance_uid))
        // ── SEND-RS (Supplement 248) ──────────────────────────────────────────
        .route("/studies/send-requests/{tx_uid}",
            post(send::handlers::send_studies)
            .get(send::handlers::check_send_studies)
            .options(http::handlers::options_send_requests))
        .route("/studies/{study_uid}/series/send-requests/{tx_uid}",
            post(send::handlers::send_series_in_study)
            .get(send::handlers::check_send_series_in_study)
            .options(http::handlers::options_send_requests))
        .route("/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}",
            post(send::handlers::send_instances_in_series)
            .get(send::handlers::check_send_instances_in_series)
            .options(http::handlers::options_send_requests))
        // ── Health ────────────────────────────────────────────────────────────
        .route("/health", get(http::handlers::get_health));

    let dicomweb_routes = dicomweb_routes
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth::require_auth));

    let mut router = Router::new()
        .route("/health", get(http::handlers::get_health))
        .nest(&mount_path, dicomweb_routes);

    if let Some(raw_path) = fhir_path {
        let fhir_mount = normalize_fhir_path(raw_path);
        let fhir_routes = crate::fhir::build_fhir_router()
            .layer(middleware::from_fn_with_state(Arc::clone(&state), auth::require_auth));
        router = router.nest(&fhir_mount, fhir_routes);
        tracing::info!(path = %fhir_mount, "FHIR frontend mounted");
    }

    router
        .layer(middleware::from_fn_with_state(Arc::clone(&state), track_http_request))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn normalize_fhir_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/fhir".to_string();
    }
    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

pub async fn run(
    fe_cfg: &DicomWebFrontendConfig,
    frontend: &FrontendConfig,
    fhir_path: Option<&str>,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    AppState::start_cleanup_task(&state);
    let router = build_router(Arc::clone(&state), &fe_cfg.path, fhir_path);
    let addr: std::net::SocketAddr = fe_cfg.bind_addr.parse()
        .with_context(|| format!("Invalid bind address: {}", fe_cfg.bind_addr))?;

    if frontend.dicomweb_tls_enabled() {
        match (&frontend.tls_cert, &frontend.tls_key) {
            (Some(cert), Some(key)) => {
                let tls = RustlsConfig::from_config(Arc::new(build_https_tls_config(
                    cert,
                    key,
                    frontend.tls_protocol_versions(),
                )?));
                info!(addr = %addr, "DICOMWeb server listening (HTTPS)");
                let handle = axum_server::Handle::new();
                let shutdown_handle = handle.clone();
                tokio::spawn(async move {
                    loop {
                        if shutdown.changed().await.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    info!("DICOMWeb server shutting down");
                    shutdown_handle.graceful_shutdown(None);
                });
                axum_server::bind_rustls(addr, tls)
                    .handle(handle)
                    .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                    .await?;
            }
            _ => {
                warn!(
                    addr = %addr,
                    "DICOMWeb frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to HTTP"
                );
                info!(addr = %addr, "DICOMWeb server listening (HTTP)");
                let listener = tokio::net::TcpListener::bind(addr).await?;
                axum::serve(listener, router)
                    .with_graceful_shutdown(async move {
                        loop {
                            if shutdown.changed().await.is_err() || *shutdown.borrow() {
                                break;
                            }
                        }
                        info!("DICOMWeb server shutting down");
                    })
                    .await?;
            }
        }
    } else {
        info!(addr = %addr, "DICOMWeb server listening (HTTP)");
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                loop {
                    if shutdown.changed().await.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                info!("DICOMWeb server shutting down");
            })
            .await?;
    }

    info!("DICOMWeb server stopped");
    Ok(())
}

fn build_https_tls_config(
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
        .ok_or_else(|| anyhow::anyhow!("No private key found in {}", key_path.display()))?;

    rustls::ServerConfig::builder_with_protocol_versions(protocol_versions)
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("Invalid TLS certificate or key")
}

#[cfg(test)]
mod tests;

