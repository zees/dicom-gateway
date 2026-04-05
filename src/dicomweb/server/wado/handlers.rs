//! Axum route handlers for WADO-RS retrieve (PS3.18 §6.5).

use std::io::Cursor;
use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use dicom_object::{meta::FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::{
    entries::IMPLICIT_VR_LITTLE_ENDIAN, TransferSyntaxIndex, TransferSyntaxRegistry,
};
use tracing::{debug, error, info};

use crate::{
    dimse::scu::{
        cget::{execute_cget, find_study_root_get_pc, CGetResult},
        client::establish_association_cget,
        encode::{encode_identifier_dataset, encode_str, encode_uid},
    },
    error::BrokerError,
    AppState,
};

const BOUNDARY: &str = "DICOMwebBrokerBoundary";

// ─── C-GET identifier builders ────────────────────────────────────────────────

fn study_identifier(study_uid: &str) -> Vec<u8> {
    encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("STUDY")),
        (0x0020, 0x000D, encode_uid(study_uid)),
    ])
}

fn series_identifier(study_uid: &str, series_uid: &str) -> Vec<u8> {
    encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("SERIES")),
        (0x0020, 0x000D, encode_uid(study_uid)),
        (0x0020, 0x000E, encode_uid(series_uid)),
    ])
}

fn instance_identifier(study_uid: &str, series_uid: &str, sop_uid: &str) -> Vec<u8> {
    encode_identifier_dataset(&[
        (0x0008, 0x0052, encode_str("IMAGE")),
        (0x0020, 0x000D, encode_uid(study_uid)),
        (0x0020, 0x000E, encode_uid(series_uid)),
        (0x0008, 0x0018, encode_uid(sop_uid)),
    ])
}

// ─── Core blocking task ───────────────────────────────────────────────────────

async fn run_cget(
    state: Arc<AppState>,
    identifier_bytes: Vec<u8>,
) -> crate::error::Result<Vec<CGetResult>> {
    let permit = Arc::clone(&state.dimse_semaphore)
        .acquire_owned()
        .await
        .map_err(|_| BrokerError::Config("DIMSE semaphore closed".into()))?;

    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        debug!("Establishing C-GET association");
        let mut assoc = establish_association_cget(&state.config.dimse)?;
        let pc_id = find_study_root_get_pc(&assoc)?;
        let results = execute_cget(&mut assoc, pc_id, 1, identifier_bytes)?;
        assoc.release().map_err(|e| BrokerError::Dimse(e.to_string()))?;
        Ok(results)
    })
    .await
    .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
}

// ─── Multipart response builder ───────────────────────────────────────────────

fn build_multipart_response(results: Vec<CGetResult>) -> Result<Response, BrokerError> {
    let mut body: Vec<u8> = Vec::new();

    for result in results {
        let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let ts = TransferSyntaxRegistry
            .get(&result.transfer_syntax_uid)
            .unwrap_or(&fallback);

        let obj = InMemDicomObject::read_dataset_with_ts(
            Cursor::new(&result.dataset_bytes),
            ts,
        )
        .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .transfer_syntax(result.transfer_syntax_uid.clone()),
            )
            .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let mut part_bytes: Vec<u8> = Vec::new();
        file_obj
            .write_all(&mut part_bytes)
            .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let header = format!(
            "--{BOUNDARY}\r\nContent-Type: application/dicom\r\nContent-Length: {}\r\n\r\n",
            part_bytes.len()
        );
        body.extend_from_slice(header.as_bytes());
        body.extend_from_slice(&part_bytes);
        body.extend_from_slice(b"\r\n");
    }

    let closing = format!("--{BOUNDARY}--\r\n");
    body.extend_from_slice(closing.as_bytes());

    let content_type = format!(
        "multipart/related; type=\"application/dicom\"; boundary=\"{BOUNDARY}\""
    );
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        body,
    )
        .into_response())
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn retrieve_study(
    State(state): State<Arc<AppState>>,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "WADO-RS: retrieve study");
    match run_cget(state, study_identifier(&study_uid)).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS study retrieve: {} instances", results.len());
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to serialise WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS study retrieve failed"); e.into_response() }
    }
}

pub async fn retrieve_series(
    State(state): State<Arc<AppState>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "WADO-RS: retrieve series");
    match run_cget(state, series_identifier(&study_uid, &series_uid)).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS series retrieve: {} instances", results.len());
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to serialise WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS series retrieve failed"); e.into_response() }
    }
}

pub async fn retrieve_instance(
    State(state): State<Arc<AppState>>,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid, "WADO-RS: retrieve instance");
    match run_cget(state, instance_identifier(&study_uid, &series_uid, &sop_uid)).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS instance retrieve: {} instances", results.len());
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to serialise WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS instance retrieve failed"); e.into_response() }
    }
}
