//! Axum route handlers for QIDO-RS (PS3.18 §6.7).
//!
//! Every handler acquires a semaphore permit (when backend is DIMSE, limiting
//! total concurrent DIMSE connections) and then offloads the blocking work to
//! tokio's blocking thread pool via `spawn_blocking`.

use std::io::Cursor;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_json::DicomJson;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use tracing::{debug, error, info};

use dicom_ul::association::CloseSocket;
use std::io::{Read, Write};

use crate::{
    archive::store::{
        cfind_to_archive_filters, instance_row_to_cfind_dataset, requested_tags,
        series_row_to_cfind_dataset, study_row_to_cfind_dataset,
    },
    backend::Backend,
    dimse::scu::{
        cfind::{execute_cfind, find_study_root_pc},
        client::{establish_association, establish_association_tls},
    },
    error::{BrokerError, Result},
    AppState,
};
use super::params::{
    build_instance_identifier, build_series_identifier, build_study_identifier,
    InstanceQueryParams, SeriesQueryParams, StudyQueryParams,
};

// ─── Response helpers ─────────────────────────────────────────────────────────

fn dicom_json_response(objects: Vec<InMemDicomObject>) -> Response {
    let array: Vec<serde_json::Value> = objects
        .iter()
        .filter_map(|obj| serde_json::to_value(DicomJson::from(obj)).ok())
        .collect();

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/dicom+json")],
        Json(array),
    )
        .into_response()
}

// ─── Core blocking task ────────────────────────────────────────────────────────

fn run_cfind_inner<S: Read + Write + CloseSocket>(
    mut assoc: dicom_ul::ClientAssociation<S>,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<InMemDicomObject>> {
    let pc_id = find_study_root_pc(&assoc)?;
    let results = execute_cfind(&mut assoc, pc_id, 1, identifier_bytes)?;
    assoc.release().map_err(|e| BrokerError::Dimse(e.to_string()))?;
    Ok(results)
}

async fn run_cfind(
    state: Arc<AppState>,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<InMemDicomObject>> {
    match state.backend.as_ref() {
        Backend::Dimse { config, semaphore } => {
            let config = Arc::clone(config);
            let permit = Arc::clone(semaphore)
                .acquire_owned()
                .await
                .map_err(|_| BrokerError::Config("DIMSE semaphore closed".into()))?;
            debug!("Semaphore acquired, spawning blocking task");

            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                debug!("Establishing DIMSE association");
                if config.tls_server_name.is_some() {
                    run_cfind_inner(establish_association_tls(&config)?, identifier_bytes)
                } else {
                    run_cfind_inner(establish_association(&config)?, identifier_bytes)
                }
            })
            .await
            .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
        }

        Backend::LocalArchive(store) => {
            let store = Arc::clone(store);
            tokio::task::spawn_blocking(move || {
                let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
                let identifier =
                    InMemDicomObject::read_dataset_with_ts(Cursor::new(&identifier_bytes), &ts)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

                let filters = cfind_to_archive_filters(&identifier);
                let req = requested_tags(&identifier);

                let level = identifier
                    .element(dicom_core::Tag(0x0008, 0x0052))
                    .ok()
                    .and_then(|e| e.value().to_str().ok().map(|s| s.trim().to_uppercase()))
                    .unwrap_or_else(|| "STUDY".to_string());

                let objects: Vec<InMemDicomObject> = match level.as_str() {
                    "SERIES" => store
                        .find_series(&filters)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?
                        .iter()
                        .filter_map(|r| series_row_to_cfind_dataset(r, &req).ok())
                        .collect(),
                    "IMAGE" | "INSTANCE" => store
                        .find_instances(&filters)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?
                        .iter()
                        .filter_map(|r| instance_row_to_cfind_dataset(r, &req).ok())
                        .collect(),
                    _ => store
                        .find_studies(&filters)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?
                        .iter()
                        .filter_map(|r| study_row_to_cfind_dataset(r, &req).ok())
                        .collect(),
                };

                Ok(objects)
            })
            .await
            .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
        }

        Backend::DicomWeb { .. } => Err(BrokerError::Config(
            "DICOMWeb client backend is not supported for QIDO queries".into(),
        )),
    }
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn search_studies(
    State(state): State<Arc<AppState>>,
    Query(params): Query<StudyQueryParams>,
) -> Response {
    info!(params = ?params, "QIDO-RS: search studies");
    let identifier = build_study_identifier(&params);
    match run_cfind(state, identifier).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO study search: {} results", objects.len());
            dicom_json_response(objects)
        }
        Err(e) => { error!(error = %e, "QIDO study search failed"); e.into_response() }
    }
}

pub async fn search_series(
    State(state): State<Arc<AppState>>,
    Path(study_uid): Path<String>,
    Query(params): Query<SeriesQueryParams>,
) -> Response {
    info!(study_uid = %study_uid, params = ?params, "QIDO-RS: search series");
    let identifier = build_series_identifier(&study_uid, &params);
    match run_cfind(state, identifier).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO series search: {} results", objects.len());
            dicom_json_response(objects)
        }
        Err(e) => { error!(error = %e, "QIDO series search failed"); e.into_response() }
    }
}

pub async fn search_instances(
    State(state): State<Arc<AppState>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
    Query(params): Query<InstanceQueryParams>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, params = ?params, "QIDO-RS: search instances");
    let identifier = build_instance_identifier(&study_uid, &series_uid, &params);
    match run_cfind(state, identifier).await {
        Ok(objects) => {
            info!(count = objects.len(), "QIDO instance search: {} results", objects.len());
            dicom_json_response(objects)
        }
        Err(e) => { error!(error = %e, "QIDO instance search failed"); e.into_response() }
    }
}
