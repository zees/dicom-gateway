//! Axum route handlers for WADO-RS retrieve (PS3.18 §6.5).

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use dicom_object::{meta::FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::{
    entries::IMPLICIT_VR_LITTLE_ENDIAN, TransferSyntaxIndex, TransferSyntaxRegistry,
};
use tracing::{debug, error, info};

use dicom_ul::association::CloseSocket;
use std::io::{Read, Write};

use crate::{
    backend::Backend,
    config::{aet_implied_port, RetrieveMethod},
    dimse::scu::{
        cget::{execute_cget, find_study_root_get_pc, CGetResult},
        cmove::{execute_cmove, find_study_root_move_pc},
        client::{
            establish_association_cget, establish_association_cget_tls,
            establish_association_cmove, establish_association_cmove_tls,
        },
        encode::{encode_identifier_dataset, encode_str, encode_uid},
    },
    error::BrokerError,
    tui::state::TransferEntry,
    AppState,
};

const BOUNDARY: &str = "DICOMwebBrokerBoundary";

// ─── Retrieve scope (replaces raw identifier bytes) ───────────────────────────

enum WadoQuery {
    Study(String),
    Series(String, String),
    Instance(String, String, String),
}

// ─── DIMSE identifier builders ────────────────────────────────────────────────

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

// ─── Core blocking tasks ──────────────────────────────────────────────────────

fn run_cget_inner<S: Read + Write + CloseSocket>(
    mut assoc: dicom_ul::ClientAssociation<S>,
    identifier_bytes: Vec<u8>,
) -> crate::error::Result<Vec<CGetResult>> {
    let pc_id = find_study_root_get_pc(&assoc)?;
    let results = execute_cget(&mut assoc, pc_id, 1, identifier_bytes)?;
    assoc.release().map_err(|e| BrokerError::Dimse(e.to_string()))?;
    Ok(results)
}

fn run_cmove_inner<S: Read + Write + CloseSocket>(
    mut assoc: dicom_ul::ClientAssociation<S>,
    identifier_bytes: Vec<u8>,
    move_aet: String,
    move_port: u16,
) -> crate::error::Result<Vec<CGetResult>> {
    let pc_id = find_study_root_move_pc(&assoc)?;
    let results = execute_cmove(&mut assoc, pc_id, 1, identifier_bytes, &move_aet, move_port)?;
    assoc.release().map_err(|e| BrokerError::Dimse(e.to_string()))?;
    Ok(results)
}

async fn run_retrieve(
    state: Arc<AppState>,
    query: WadoQuery,
) -> crate::error::Result<Vec<CGetResult>> {
    match state.backend.as_ref() {
        Backend::Dimse { config, semaphore } => {
            let config = Arc::clone(config);
            let permit = Arc::clone(semaphore)
                .acquire_owned()
                .await
                .map_err(|_| BrokerError::Config("DIMSE semaphore closed".into()))?;

            let identifier_bytes = match &query {
                WadoQuery::Study(s) => study_identifier(s),
                WadoQuery::Series(st, se) => series_identifier(st, se),
                WadoQuery::Instance(st, se, so) => instance_identifier(st, se, so),
            };

            match &config.retrieve_method {
                RetrieveMethod::CGet => {
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        debug!("Establishing C-GET association");
                        if config.tls_server_name.is_some() {
                            run_cget_inner(establish_association_cget_tls(&config)?, identifier_bytes)
                        } else {
                            run_cget_inner(establish_association_cget(&config)?, identifier_bytes)
                        }
                    })
                    .await
                    .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
                }

                RetrieveMethod::CMove => {
                    let move_aet = config.move_aet.clone().ok_or_else(|| {
                        BrokerError::Config("retrieve_method = \"c_move\" requires move_aet".into())
                    })?;
                    let move_port = config.move_port
                        .or_else(|| aet_implied_port(&move_aet))
                        .ok_or_else(|| {
                            BrokerError::Config(
                                "C-MOVE: move_port is not set and move_aet does not encode a port \
                                 (expected RET<port> format)".into(),
                            )
                        })?;

                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        debug!("Establishing C-MOVE association");
                        if config.tls_server_name.is_some() {
                            run_cmove_inner(
                                establish_association_cmove_tls(&config)?,
                                identifier_bytes,
                                move_aet,
                                move_port,
                            )
                        } else {
                            run_cmove_inner(
                                establish_association_cmove(&config)?,
                                identifier_bytes,
                                move_aet,
                                move_port,
                            )
                        }
                    })
                    .await
                    .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
                }
            }
        }

        Backend::LocalArchive(store) => {
            let store = Arc::clone(store);
            tokio::task::spawn_blocking(move || {
                let stored = match &query {
                    WadoQuery::Study(uid) => store
                        .get_instances_for_study(uid)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?,
                    WadoQuery::Series(_, uid) => store
                        .get_instances_for_series(uid)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?,
                    WadoQuery::Instance(_, _, uid) => store
                        .get_instance(uid)
                        .map_err(|e| BrokerError::DicomParse(e.to_string()))?,
                };

                stored
                    .into_iter()
                    .map(|si| {
                        let dataset_bytes = std::fs::read(&si.file_path)
                            .map_err(|e| BrokerError::Io(e))?;
                        Ok(CGetResult {
                            sop_class_uid: si.sop_class_uid,
                            sop_instance_uid: si.sop_instance_uid,
                            transfer_syntax_uid: si.transfer_syntax,
                            dataset_bytes,
                        })
                    })
                    .collect()
            })
            .await
            .map_err(|e| BrokerError::Config(format!("spawn_blocking join error: {e}")))?
        }

        Backend::DicomWeb { .. } => Err(BrokerError::Config(
            "DICOMWeb client backend is not supported for WADO retrieve".into(),
        )),
    }
}

// ─── Multipart response builder ───────────────────────────────────────────────

fn build_multipart_response(results: Vec<CGetResult>) -> Result<Response, BrokerError> {
    let mut body: Vec<u8> = Vec::new();

    for result in results {
        let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let ts = TransferSyntaxRegistry
            .get(&result.transfer_syntax_uid)
            .unwrap_or(&fallback);

        let obj = InMemDicomObject::read_dataset_with_ts(Cursor::new(&result.dataset_bytes), ts)
            .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(&result.sop_class_uid)
                    .media_storage_sop_instance_uid(&result.sop_instance_uid)
                    .transfer_syntax(&result.transfer_syntax_uid),
            )
            .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let mut part_bytes: Vec<u8> = Vec::new();
        file_obj
            .write_all(&mut part_bytes)
            .map_err(|e| BrokerError::DicomParse(e.to_string()))?;

        let part_header = format!(
            "--{BOUNDARY}\r\nContent-Type: application/dicom\r\nContent-Length: {}\r\n\r\n",
            part_bytes.len()
        );
        body.extend_from_slice(part_header.as_bytes());
        body.extend_from_slice(&part_bytes);
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());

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

// ─── Outgoing transfer recording ─────────────────────────────────────────────

fn record_wado_outgoing(
    state: &AppState,
    results: &[CGetResult],
    study_uid: &str,
    series_uid: &str,
    peer_addr: &str,
) {
    for result in results {
        state.broker.push_outgoing(TransferEntry {
            seq: state.broker.next_seq(),
            sop_instance_uid: result.sop_instance_uid.clone(),
            sop_class_uid: result.sop_class_uid.clone(),
            study_instance_uid: study_uid.to_string(),
            series_instance_uid: series_uid.to_string(),
            peer_aet: String::new(),
            peer_addr: peer_addr.to_string(),
            incoming: false,
            time: SystemTime::now(),
        });
    }
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn retrieve_study(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "WADO-RS: retrieve study");
    let peer_addr = addr.to_string();
    match run_retrieve(Arc::clone(&state), WadoQuery::Study(study_uid.clone())).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS study retrieve: {} instances", results.len());
            record_wado_outgoing(&state, &results, &study_uid, "", &peer_addr);
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS study retrieve failed"); e.into_response() }
    }
}

pub async fn retrieve_series(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "WADO-RS: retrieve series");
    let peer_addr = addr.to_string();
    match run_retrieve(Arc::clone(&state), WadoQuery::Series(study_uid.clone(), series_uid.clone())).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS series retrieve: {} instances", results.len());
            record_wado_outgoing(&state, &results, &study_uid, &series_uid, &peer_addr);
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS series retrieve failed"); e.into_response() }
    }
}

pub async fn retrieve_instance(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid, "WADO-RS: retrieve instance");
    let peer_addr = addr.to_string();
    match run_retrieve(Arc::clone(&state), WadoQuery::Instance(study_uid.clone(), series_uid.clone(), sop_uid)).await {
        Ok(results) if results.is_empty() => StatusCode::NO_CONTENT.into_response(),
        Ok(results) => {
            info!(count = results.len(), "WADO-RS instance retrieve: {} instances", results.len());
            record_wado_outgoing(&state, &results, &study_uid, &series_uid, &peer_addr);
            match build_multipart_response(results) {
                Ok(r) => r,
                Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
            }
        }
        Err(e) => { error!(error = %e, "WADO-RS instance retrieve failed"); e.into_response() }
    }
}
