//! Axum route handlers for OPTIONS and health endpoints.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::info;

use crate::AppState;

/// `GET /health`
pub async fn get_health(
    State(_state): State<Arc<AppState>>,
) -> Response {
    info!("Health: Get health state");
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dicom+json")],
        Json("{ \"status\": \"ok\" }"),
    )
        .into_response()
}
