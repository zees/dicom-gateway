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
//! Axum route handlers for OPTIONS and health endpoints.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::{info, warn};

use crate::{backend::BackendTrait, AppState};

/// PS3.18 Annex H — Capabilities Representation, returned for OPTIONS requests
/// when the client sends `Accept: application/dicom+json`.
///
/// Built once at startup rather than held as a static, because the `changes`
/// resource is advertised only where the feed is actually served. The key's
/// presence *is* the feature flag: a client that does not find it never asks
/// for the feed and never has to read a 404 as "not supported". Built from the
/// same `changes_enabled` predicate that registers the route, so the two cannot
/// disagree.
pub fn build_capabilities(changes_enabled: bool) -> serde_json::Value {
    let mut doc = serde_json::json!({
        "studies": {
            "QIDO-RS": {
                "description": "Search for Studies, Series, and Instances",
                "mimeTypes": ["application/dicom+json"],
                "queryParameters": [
                    "StudyDate", "StudyTime", "AccessionNumber", "ModalitiesInStudy",
                    "ReferringPhysicianName", "StudyDescription", "PatientName", "PatientID",
                    "StudyInstanceUID", "StudyID", "Modality", "SeriesInstanceUID",
                    "SeriesNumber", "SeriesDescription", "PerformedProcedureStepStartDate",
                    "SOPClassUID", "SOPInstanceUID", "InstanceNumber"
                ]
            },
            "WADO-RS": {
                "description": "Retrieve Studies, Series, and Instances",
                "mimeTypes": ["multipart/related; type=\"application/dicom\""]
            },
            "STOW-RS": {
                "description": "Store Instances",
                "mimeTypes": ["multipart/related; type=\"application/dicom\""]
            },
            "SEND-RS": {
                "description": "Server-side push to a STOW-RS destination (Supplement 248)",
                "mimeTypes": ["application/dicom+json"]
            }
        }
    });

    if changes_enabled {
        // `queryParameters` is self-describing, so a client can check for the
        // parameter it needs (`level`, say) instead of assuming it. Growing the
        // list is how this contract evolves without a version number.
        doc["changes"] = serde_json::json!({
            "CHANGES-RS": {
                "description": "Monotonic change log for the local archive (private extension)",
                "mimeTypes": ["application/json"],
                "queryParameters": ["since", "limit", "patient", "level"],
                // `queryParameters` says the parameter exists; it cannot say
                // which values work. A client that needs a particular collapse
                // level has to be able to check for it, so the accepted values
                // are advertised too — adding one here is how a new level ships
                // without a version number.
                "levels": ["instance", "patient", "series"]
            }
        });
    }
    doc
}

fn options_response(state: &AppState, allow: &'static str, headers: &HeaderMap) -> Response {
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/dicom+json"));

    if wants_json {
        (
            StatusCode::OK,
            [
                (header::ALLOW, allow),
                (header::CONTENT_TYPE, "application/dicom+json"),
            ],
            Json(state.capabilities.as_ref().clone()),
        )
            .into_response()
    } else {
        (StatusCode::OK, [(header::ALLOW, allow)]).into_response()
    }
}

/// `GET /dicomweb/capabilities` — the same document as `OPTIONS /dicomweb`, for
/// clients and proxies that handle OPTIONS poorly. A convenience alias, **not**
/// the PS3.18 Retrieve Capabilities transaction, which is the OPTIONS form.
pub async fn get_capabilities(State(state): State<Arc<AppState>>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dicom+json")],
        Json(state.capabilities.as_ref().clone()),
    )
        .into_response()
}

/// `OPTIONS /dicomweb` — service root (PS3.18 §8.9)
pub async fn options_service_root(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies`
pub async fn options_studies(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, POST, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}`
pub async fn options_study(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series`
pub async fn options_series(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}`
pub async fn options_series_uid(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances`
pub async fn options_instances(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}`
pub async fn options_instance_uid(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}`
pub async fn options_send_requests(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, "GET, POST, OPTIONS", &headers)
}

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
        Err(e) => {
            warn!(error = %e, "Health check: backend echo failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "application/dicom+json")],
                Json(serde_json::json!({ "status": "error", "detail": e.to_string() })),
            )
                .into_response()
        }
    }
}
