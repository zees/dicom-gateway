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
//! Axum route handlers for WADO-RS retrieve (PS3.18 §6.5).

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    extract::{ConnectInfo, Extension, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use dicom_object::{meta::FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::{
    entries::IMPLICIT_VR_LITTLE_ENDIAN, TransferSyntaxIndex, TransferSyntaxRegistry,
};
use tracing::{error, info};

use tokio::sync::mpsc;

use crate::{
    backend::{BackendTrait, InstanceData, InstanceId},
    dicomweb::server::auth::AuthToken,
    error::GatewayError,
    tui::state::{TransferEntry, TransferProtocol},
    AppState,
};

const BOUNDARY: &str = "DICOMwebGatewayBoundary";

async fn collect_retrieve(
    retrieve: anyhow::Result<mpsc::Receiver<anyhow::Result<InstanceData>>>,
) -> Result<Vec<InstanceData>, GatewayError> {
    let mut rx = retrieve.map_err(|e| GatewayError::Config(e.to_string()))?;
    let mut results = Vec::new();
    while let Some(item) = rx.recv().await {
        results.push(item.map_err(|e| GatewayError::Config(e.to_string()))?);
    }
    Ok(results)
}

// ─── Multipart response builder ───────────────────────────────────────────────

fn build_multipart_response(results: Vec<InstanceData>) -> Result<Response, GatewayError> {
    let mut body: Vec<u8> = Vec::new();

    for result in results {
        let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let ts = TransferSyntaxRegistry
            .get(&result.transfer_syntax)
            .unwrap_or(&fallback);

        let obj = InMemDicomObject::read_dataset_with_ts(Cursor::new(&result.bytes), ts)
            .map_err(|e| GatewayError::DicomParse(e.to_string()))?;

        let file_obj = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(&result.sop_class_uid)
                    .media_storage_sop_instance_uid(&result.sop_instance_uid)
                    .transfer_syntax(&result.transfer_syntax),
            )
            .map_err(|e| GatewayError::DicomParse(e.to_string()))?;

        let mut part_bytes: Vec<u8> = Vec::new();
        file_obj
            .write_all(&mut part_bytes)
            .map_err(|e| GatewayError::DicomParse(e.to_string()))?;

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
    results: &[InstanceData],
    study_uid: &str,
    series_uid: &str,
    peer_addr: &str,
) {
    for result in results {
        state.gateway.push_outgoing(TransferEntry {
            seq: state.gateway.next_seq(),
            sop_instance_uid: result.sop_instance_uid.clone(),
            sop_class_uid: result.sop_class_uid.clone(),
            study_instance_uid: study_uid.to_string(),
            series_instance_uid: series_uid.to_string(),
            peer_aet: String::new(),
            peer_addr: peer_addr.to_string(),
            incoming: false,
            protocol: TransferProtocol::DicomWeb,
            time: SystemTime::now(),
        });
    }
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn retrieve_study(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "WADO-RS: retrieve study");
    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());
    let id = InstanceId::Study { study_uid: study_uid.clone() };
    let results = match collect_retrieve(state.backend.retrieve(&id, token).await).await {
        Err(e) => { error!(error = %e, "WADO-RS study retrieve failed"); return e.into_response(); }
        Ok(r) => r,
    };
    if results.is_empty() { return StatusCode::NO_CONTENT.into_response(); }
    info!(count = results.len(), "WADO-RS study retrieve: {} instances", results.len());
    record_wado_outgoing(&state, &results, &study_uid, "", &peer_addr);
    match build_multipart_response(results) {
        Ok(r) => r,
        Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
    }
}

pub async fn retrieve_series(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "WADO-RS: retrieve series");
    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());
    let id = InstanceId::Series { study_uid: study_uid.clone(), series_uid: series_uid.clone() };
    let results = match collect_retrieve(state.backend.retrieve(&id, token).await).await {
        Err(e) => { error!(error = %e, "WADO-RS series retrieve failed"); return e.into_response(); }
        Ok(r) => r,
    };
    if results.is_empty() { return StatusCode::NO_CONTENT.into_response(); }
    info!(count = results.len(), "WADO-RS series retrieve: {} instances", results.len());
    record_wado_outgoing(&state, &results, &study_uid, &series_uid, &peer_addr);
    match build_multipart_response(results) {
        Ok(r) => r,
        Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
    }
}

pub async fn retrieve_instance(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid, "WADO-RS: retrieve instance");
    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());
    let id = InstanceId::Instance { study_uid: study_uid.clone(), series_uid: series_uid.clone(), sop_uid };
    let results = match collect_retrieve(state.backend.retrieve(&id, token).await).await {
        Err(e) => { error!(error = %e, "WADO-RS instance retrieve failed"); return e.into_response(); }
        Ok(r) => r,
    };
    if results.is_empty() { return StatusCode::NO_CONTENT.into_response(); }
    info!(count = results.len(), "WADO-RS instance retrieve: {} instances", results.len());
    record_wado_outgoing(&state, &results, &study_uid, &series_uid, &peer_addr);
    match build_multipart_response(results) {
        Ok(r) => r,
        Err(e) => { error!(error = %e, "Failed to build WADO-RS response"); e.into_response() }
    }
}
