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

use std::sync::{Arc, LazyLock};

use axum::{
    extract::State,
    http::{HeaderMap, header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::{info, warn};

use crate::{backend::BackendTrait, AppState};

// PS3.18 Annex H — Capabilities Representation, returned for OPTIONS requests
// when the client sends `Accept: application/dicom+json`.
static CAPABILITIES: LazyLock<serde_json::Value> = LazyLock::new(|| {
    serde_json::json!({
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
    })
});

fn options_response(allow: &'static str, headers: &HeaderMap) -> Response {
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
            Json(CAPABILITIES.clone()),
        )
            .into_response()
    } else {
        (StatusCode::OK, [(header::ALLOW, allow)]).into_response()
    }
}

/// `OPTIONS /dicomweb` — service root (PS3.18 §8.9)
pub async fn options_service_root(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies`
pub async fn options_studies(headers: HeaderMap) -> Response {
    options_response("GET, POST, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}`
pub async fn options_study(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series`
pub async fn options_series(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}`
pub async fn options_series_uid(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances`
pub async fn options_instances(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}`
pub async fn options_instance_uid(headers: HeaderMap) -> Response {
    options_response("GET, OPTIONS", &headers)
}

/// `OPTIONS /dicomweb/studies/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}`
pub async fn options_send_requests(headers: HeaderMap) -> Response {
    options_response("GET, POST, OPTIONS", &headers)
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
