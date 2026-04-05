//! Axum route handlers for QIDO-RS (PS3.18 §6.7).
//!
//! Every handler acquires a semaphore permit (limiting total concurrent DIMSE
//! connections) and then offloads the blocking DIMSE work to tokio's blocking
//! thread pool via `spawn_blocking`.

use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_json::DicomJson;
use dicom_object::InMemDicomObject;
use tracing::{debug, error, info};

use crate::{
    dimse::scu::{
        cfind::{execute_cfind, find_study_root_pc},
        client::establish_association,
    },
    error::{BrokerError, Result},
};
use super::params::{
    build_instance_identifier, build_series_identifier, build_study_identifier,
    InstanceQueryParams, SeriesQueryParams, StudyQueryParams,
};
use crate::AppState;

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

async fn run_cfind(
    state: Arc<AppState>,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<InMemDicomObject>> {
    debug!("Acquiring DIMSE semaphore");
    let permit = Arc::clone(&state.dimse_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| BrokerError::Config("DIMSE semaphore closed".into()))?;
    debug!("Semaphore acquired, spawning blocking task");

    tokio::task::spawn_blocking(move || {
        let _permit = permit;

        debug!("Establishing DIMSE association");
        let mut assoc = establish_association(&state.config.dimse)?;
        debug!("Association established");

        let pc_id = find_study_root_pc(&assoc)?;
        debug!(pc_id, "Presentation context found");

        debug!("Executing C-FIND");
        let results = execute_cfind(&mut assoc, pc_id, 1, identifier_bytes)?;
        debug!(count = results.len(), "C-FIND returned results");

        assoc
            .release()
            .map_err(|e| BrokerError::Dimse(e.to_string()))?;

        Ok(results)
    })
    .await
    .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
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
