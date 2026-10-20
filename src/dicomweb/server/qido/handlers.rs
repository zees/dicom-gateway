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
//! Axum route handlers for QIDO-RS (PS3.18 §6.7).

use std::io::Cursor;
use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, RawQuery, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_json::DicomJson;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use tracing::{error, info};

use crate::{
    backend::{Backend, BackendTrait, FindQuery},
    dicomweb::server::auth::AuthToken,
    dimse::scp::mapping::query_level,
    dicomweb::server::perf::meter_of,
    error::{GatewayError, Result},
    perf::OpMeter,
    AppState,
};
use super::params::{
    add_query_keys, build_instance_identifier, build_series_identifier, build_study_identifier,
    InstanceQueryParams, Page, SeriesQueryParams, StudyQueryParams,
};

// ─── Response helpers ─────────────────────────────────────────────────────────

/// What PS3.18 §8.3.4.4 has a server say when `limit` cut the matches short.
const TRUNCATED_WARNING: &str = "299 dicom-gateway: \"The number of results exceeded the \
    maximum supported by the server. Additional results can be requested.\"";

/// The `page` of `objects` as a DICOM JSON response.
pub(crate) fn dicom_json_response(mut objects: Vec<InMemDicomObject>, page: Page) -> Response {
    let truncated = page.apply(&mut objects);
    let array: Vec<serde_json::Value> = objects
        .iter()
        .filter_map(|obj| serde_json::to_value(DicomJson::from(obj)).ok())
        .collect();

    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dicom+json")],
        Json(array),
    )
        .into_response();
    if truncated {
        response
            .headers_mut()
            .insert(header::WARNING, HeaderValue::from_static(TRUNCATED_WARNING));
    }
    response
}

// ─── Core dispatch ────────────────────────────────────────────────────────────

/// Run the C-FIND a QIDO-RS search was translated into against `backend`.
/// `page` is the one the response will show: a backend may stop at its end.
///
/// Shared with the archive browser, which answers the same searches on a
/// listener of its own.
pub(crate) async fn run_cfind(
    backend: &Backend,
    identifier_bytes: Vec<u8>,
    token: Option<&str>,
    meter: &OpMeter,
    page: Option<Page>,
) -> Result<Vec<InMemDicomObject>> {
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let identifier = InMemDicomObject::read_dataset_with_ts(Cursor::new(&identifier_bytes), &ts)
        .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    let query = FindQuery { level, identifier, max_results: page.and_then(Page::max_results) };
    let objects = meter
        .backend(backend.find(&query, token))
        .await
        .map_err(|e| GatewayError::from_backend(e, backend.is_relay()))?;
    meter.instances(objects.len() as u64);
    Ok(objects)
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn search_studies(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Option<AuthToken>>,
    meter: Option<Extension<OpMeter>>,
    Query(params): Query<StudyQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    info!(params = ?params, "QIDO-RS: search studies");
    let token = auth.map(|t| t.0);
    let identifier = match add_query_keys(build_study_identifier(&params), raw.as_deref()) {
        Ok(identifier) => identifier,
        Err(e) => return e.into_response(),
    };
    match run_cfind(&state.backend, identifier, token.as_deref(), &meter_of(meter), Some(params.page())).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO study search: {} results", objects.len());
            dicom_json_response(objects, params.page())
        }
        Err(e) => { error!(error = %e, "QIDO study search failed"); e.into_response() }
    }
}

pub async fn search_series(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Option<AuthToken>>,
    meter: Option<Extension<OpMeter>>,
    Path(study_uid): Path<String>,
    Query(params): Query<SeriesQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    info!(study_uid = %study_uid, params = ?params, "QIDO-RS: search series");
    let token = auth.map(|t| t.0);
    let identifier = match add_query_keys(build_series_identifier(&study_uid, &params), raw.as_deref()) {
        Ok(identifier) => identifier,
        Err(e) => return e.into_response(),
    };
    let meter = meter_of(meter);
    meter.scope(Some(&study_uid), None, None);
    match run_cfind(&state.backend, identifier, token.as_deref(), &meter, Some(params.page())).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO series search: {} results", objects.len());
            dicom_json_response(objects, params.page())
        }
        Err(e) => { error!(error = %e, "QIDO series search failed"); e.into_response() }
    }
}

pub async fn search_instances(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<Option<AuthToken>>,
    meter: Option<Extension<OpMeter>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
    Query(params): Query<InstanceQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, query = ?raw, "QIDO-RS: search instances");
    let token = auth.map(|t| t.0);
    let built = build_instance_identifier(&study_uid, &series_uid, &params);
    let identifier = match add_query_keys(built, raw.as_deref()) {
        Ok(identifier) => identifier,
        Err(e) => return e.into_response(),
    };
    let meter = meter_of(meter);
    meter.scope(Some(&study_uid), Some(&series_uid), None);
    match run_cfind(&state.backend, identifier, token.as_deref(), &meter, Some(params.page())).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO instance search: {} results", objects.len());
            dicom_json_response(objects, params.page())
        }
        Err(e) => { error!(error = %e, "QIDO instance search failed"); e.into_response() }
    }
}
