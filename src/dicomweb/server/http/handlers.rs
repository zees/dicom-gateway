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

use crate::{backend::BackendTrait, config::{DicomWebService, FrontendEncoding}, AppState};

/// PS3.18 Annex H — Capabilities Representation, returned for OPTIONS requests
/// when the client sends `Accept: application/dicom+json`.
///
/// Built once at startup rather than held as a static, because the `changes`
/// resource is advertised only where the feed is actually served. The key's
/// presence *is* the feature flag: a client that does not find it never asks
/// for the feed and never has to read a 404 as "not supported". Built from the
/// same `changes_enabled` predicate that registers the route, so the two cannot
/// disagree.
///
/// A service in `disabled` is left out the same way: the document describes
/// the routes that are actually registered.
///
/// `encoding` leaves out the media types and resources the frontend does not
/// serve.
pub fn build_capabilities(
    changes_enabled: bool,
    disabled: &[DicomWebService],
    encoding: FrontendEncoding,
    serves_metadata: bool,
) -> serde_json::Value {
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
                "description": "Retrieve Studies, Series, and Instances, their metadata, bulk data and frames",
                "mimeTypes": [
                    "multipart/related; type=\"application/dicom\"",
                    "application/dicom+json",
                    "multipart/related; type=\"application/octet-stream\""
                ],
                "resources": ["study", "series", "instance", "metadata", "bulkdata", "frames"]
            },
            "STOW-RS": {
                "description": "Store Instances",
                "mimeTypes": [
                    "multipart/related; type=\"application/dicom\"",
                    "multipart/related; type=\"application/dicom+json\""
                ]
            },
            "SEND-RS": {
                "description": "Server-side push to a STOW-RS destination (Supplement 248)",
                "mimeTypes": ["application/dicom+json"]
            }
        }
    });

    // Metadata, bulk data and frames need a backend that can make them, as
    // well as a frontend that offers JSON; JSON STOW-RS only needs the latter.
    let wado_json = encoding.json() && serves_metadata;
    let keep = |json_side: bool| move |mime: &serde_json::Value| {
        let mime = mime.as_str().unwrap_or_default();
        let json = mime.contains("dicom+json") || mime.contains("octet-stream");
        if json { json_side } else { encoding.binary() }
    };
    for (service, json_side) in [("WADO-RS", wado_json), ("STOW-RS", encoding.json())] {
        if let Some(types) = doc["studies"][service]["mimeTypes"].as_array_mut() {
            types.retain(keep(json_side));
        }
    }
    if let Some(resources) = doc["studies"]["WADO-RS"]["resources"].as_array_mut() {
        resources.retain(|r| {
            let json = matches!(r.as_str(), Some("metadata" | "bulkdata" | "frames"));
            if json { wado_json } else { encoding.binary() }
        });
    }

    if let Some(studies) = doc["studies"].as_object_mut() {
        for service in disabled {
            studies.remove(service.label());
        }
    }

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

/// The `Allow` header for a resource: each method whose service is enabled,
/// then OPTIONS, which every registered resource answers.
pub fn allow(state: &AppState, methods: &[(&str, Option<DicomWebService>)]) -> String {
    methods
        .iter()
        .filter(|(_, service)| service.is_none_or(|s| state.service_enabled(s)))
        .map(|(method, _)| *method)
        .chain(["OPTIONS"])
        .collect::<Vec<_>>()
        .join(", ")
}

/// `Allow` for a WADO-RS resource, which also takes the DELETE extension.
pub fn allow_retrieve_resource(state: &AppState) -> String {
    let delete = if state.allow_delete { vec![("DELETE", None)] } else { Vec::new() };
    allow(state, &[[("GET", Some(DicomWebService::Wado))].as_slice(), &delete].concat())
}

fn options_response(state: &AppState, allow: String, headers: &HeaderMap) -> Response {
    let wants_json = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/dicom+json"));

    if wants_json {
        (
            StatusCode::OK,
            [
                (header::ALLOW, allow.as_str()),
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
    options_response(&state, allow(&state, &[("GET", None)]), &headers)
}

/// `OPTIONS /dicomweb/studies`
pub async fn options_studies(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let methods = [("GET", Some(DicomWebService::Qido)), ("POST", Some(DicomWebService::Stow))];
    options_response(&state, allow(&state, &methods), &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}`
pub async fn options_study(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow_retrieve_resource(&state), &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series`
pub async fn options_series(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow(&state, &[("GET", Some(DicomWebService::Qido))]), &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}`
pub async fn options_series_uid(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow_retrieve_resource(&state), &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances`
pub async fn options_instances(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow(&state, &[("GET", Some(DicomWebService::Qido))]), &headers)
}

/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}`
pub async fn options_instance_uid(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow_retrieve_resource(&state), &headers)
}

/// `OPTIONS` of the WADO-RS metadata, bulk data and frames resources. GET is
/// left out where the backend cannot make them, and answers 501.
pub async fn options_wado_get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let methods: &[_] = if state.backend.serves_metadata() {
        &[("GET", Some(DicomWebService::Wado))]
    } else {
        &[]
    };
    options_response(&state, allow(&state, methods), &headers)
}

/// `OPTIONS /dicomweb/studies/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/send-requests/{tx_uid}`
/// `OPTIONS /dicomweb/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}`
pub async fn options_send_requests(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    options_response(&state, allow(&state, &[("GET", None), ("POST", None)]), &headers)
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
