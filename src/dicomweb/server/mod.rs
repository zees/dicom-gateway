//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod http;
pub mod qido;
pub mod stow;
pub mod wado;

use std::sync::Arc;

use anyhow::Result;
use axum::{routing::{get, post}, Router};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::{app_state::AppState, config::DicomWebFrontendConfig};

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        // ── QIDO-RS (PS3.18 §6.7) ────────────────────────────────────────────
        .route("/dicomweb/studies",
            get(qido::handlers::search_studies))
        .route("/dicomweb/studies/:study_uid/series",
            get(qido::handlers::search_series))
        .route("/dicomweb/studies/:study_uid/series/:series_uid/instances",
            get(qido::handlers::search_instances))
        // ── WADO-RS (PS3.18 §6.5) ────────────────────────────────────────────
        .route("/dicomweb/studies/:study_uid",
            get(wado::handlers::retrieve_study))
        .route("/dicomweb/studies/:study_uid/series/:series_uid",
            get(wado::handlers::retrieve_series))
        .route("/dicomweb/studies/:study_uid/series/:series_uid/instances/:sop_uid",
            get(wado::handlers::retrieve_instance))
        // ── STOW-RS (PS3.18 §6.6) ────────────────────────────────────────────
        .route("/dicomweb/studies",
            post(stow::handlers::store_instances))
        // ── Health ────────────────────────────────────────────────────────────
        .route("/health",
            get(http::handlers::get_health))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub async fn run(
    cfg: &DicomWebFrontendConfig,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let router = build_router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.bind_addr).await?;
    info!(addr = %cfg.bind_addr, "DICOMWeb server listening");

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

    info!("DICOMWeb server stopped");
    Ok(())
}
