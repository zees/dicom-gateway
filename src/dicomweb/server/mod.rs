//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod http;
pub mod qido;
pub mod stow;
pub mod wado;

use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{extract::State, middleware, response::Response, routing::{get, post}, Router};
use axum_server::tls_rustls::RustlsConfig;
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::{app_state::AppState, config::{DicomWebFrontendConfig, FrontendConfig}};

async fn track_http_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    state.broker.inc_http();
    let response = next.run(request).await;
    state.broker.dec_http();
    response
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        // ── QIDO-RS (PS3.18 §6.7) ────────────────────────────────────────────
        .route("/dicomweb/studies",
            get(qido::handlers::search_studies))
        .route("/dicomweb/studies/{study_uid}/series",
            get(qido::handlers::search_series))
        .route("/dicomweb/studies/{study_uid}/series/{series_uid}/instances",
            get(qido::handlers::search_instances))
        // ── WADO-RS (PS3.18 §6.5) ────────────────────────────────────────────
        .route("/dicomweb/studies/{study_uid}",
            get(wado::handlers::retrieve_study))
        .route("/dicomweb/studies/{study_uid}/series/{series_uid}",
            get(wado::handlers::retrieve_series))
        .route("/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}",
            get(wado::handlers::retrieve_instance))
        // ── STOW-RS (PS3.18 §6.6) ────────────────────────────────────────────
        .route("/dicomweb/studies",
            post(stow::handlers::store_instances))
        // ── Health ────────────────────────────────────────────────────────────
        .route("/health",
            get(http::handlers::get_health))
        .route("/dicomweb/health",
            get(http::handlers::get_health))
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
    let router = build_router(state);
    let addr: std::net::SocketAddr = fe_cfg.bind_addr.parse()
        .with_context(|| format!("Invalid bind address: {}", fe_cfg.bind_addr))?;

    match (&frontend.tls_cert, &frontend.tls_key) {
        (Some(cert), Some(key)) => {
            let tls = RustlsConfig::from_pem_file(cert, key).await
                .with_context(|| format!(
                    "Failed to load TLS certificate ({}) or key ({})",
                    cert.display(), key.display()
                ))?;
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
                .serve(router.into_make_service())
                .await?;
        }
        (None, None) => {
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
        _ => {
            anyhow::bail!(
                "frontend.dicomweb: both tls_cert and tls_key must be set together"
            );
        }
    }

    info!("DICOMWeb server stopped");
    Ok(())
}
