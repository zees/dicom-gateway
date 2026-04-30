//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod http;
pub mod qido;
pub mod stow;
pub mod wado;

use std::{io::BufReader, net::SocketAddr, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use anyhow::{Context, Result};
use axum::{extract::State, middleware, response::Response, routing::{get, post}, Router};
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
    broker: Arc<crate::tui::BrokerState>,
    finished: AtomicBool,
}

impl Drop for InFlightHttpRequest {
    fn drop(&mut self) {
        if !self.inner.finished.swap(true, Ordering::AcqRel) {
            self.inner.broker.dec_http();
        }
    }
}

async fn track_http_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    state.broker.inc_http();
    let mut response = next.run(request).await;
    response.extensions_mut().insert(InFlightHttpRequest {
        inner: Arc::new(InFlightHttpRequestInner {
            broker: Arc::clone(&state.broker),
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

pub fn build_router(state: Arc<AppState>, mount_path: &str) -> Router {
    let mount_path = normalize_mount_path(mount_path);

    let dicomweb_routes = Router::new()
        // ── QIDO-RS (PS3.18 §6.7) ────────────────────────────────────────────
        .route("/studies",
            get(qido::handlers::search_studies))
        .route("/studies/{study_uid}/series",
            get(qido::handlers::search_series))
        .route("/studies/{study_uid}/series/{series_uid}/instances",
            get(qido::handlers::search_instances))
        // ── WADO-RS (PS3.18 §6.5) ────────────────────────────────────────────
        .route("/studies/{study_uid}",
            get(wado::handlers::retrieve_study))
        .route("/studies/{study_uid}/series/{series_uid}",
            get(wado::handlers::retrieve_series))
        .route("/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}",
            get(wado::handlers::retrieve_instance))
        // ── STOW-RS (PS3.18 §6.6) ────────────────────────────────────────────
        .route("/studies",
            post(stow::handlers::store_instances))
        .route("/health", get(http::handlers::get_health));

    Router::new()
        .route("/health", get(http::handlers::get_health))
        .nest(&mount_path, dicomweb_routes)
        .layer(middleware::from_fn_with_state(Arc::clone(&state), track_http_request))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub async fn run(
    fe_cfg: &DicomWebFrontendConfig,
    frontend: &FrontendConfig,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let router = build_router(state, &fe_cfg.path);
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
