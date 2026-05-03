/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! Axum route handlers for OPTIONS and health endpoints.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::info;

use crate::{backend::BackendTrait, AppState};

/// `GET /health`
pub async fn get_health(State(state): State<Arc<AppState>>) -> Response {
    info!("Health: Get health state");
    match state.backend.echo().await {
        Ok(_) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/dicom+json")],
            Json(serde_json::json!({ "status": "ok" })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::CONTENT_TYPE, "application/dicom+json")],
            Json(serde_json::json!({ "status": "error", "detail": e.to_string() })),
        )
            .into_response(),
    }
}
