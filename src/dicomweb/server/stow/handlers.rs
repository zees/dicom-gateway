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
//! Axum route handler for STOW-RS (PS3.18 §6.6).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::{error, info, warn};

use crate::{
    backend::{BackendTrait, InstanceData},
    dicomweb::part10::parse_part,
    dicomweb::server::{auth::AuthToken, perf::meter_of},
    dimse::scp::pdu::extract_transfer_uids,
    perf::OpMeter,
    error::GatewayError,
    tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol},
    AppState,
};

struct StowInstance {
    data: InstanceData,
    study_instance_uid: String,
    series_instance_uid: String,
}

/// Parse the multipart body into instances.
///
/// The request body is parsed **as it arrives** (no full-body buffering);
/// only the File Meta group of each part is decoded and the dataset bytes
/// are forwarded verbatim in their **original** transfer syntax (the
/// backends store/propose that syntax faithfully). Study/Series UIDs for
/// the subscription event and transfer log come from an early-terminating
/// token read that stops long before PixelData.
async fn parse_instances(
    content_type: &str,
    body: Body,
) -> Result<Vec<StowInstance>, GatewayError> {
    // multer::parse_boundary only accepts multipart/form-data; DICOM STOW-RS uses
    // multipart/related, so extract the boundary parameter directly.
    let boundary = content_type
        .split(';')
        .find_map(|part| {
            let part = part.trim();
            part.strip_prefix("boundary=")
                .map(|b| b.trim_matches('"').to_string())
        })
        .ok_or_else(|| GatewayError::Config("Missing boundary in Content-Type".to_string()))?;

    let mut mp = multer::Multipart::new(body.into_data_stream(), boundary);

    let mut instances = Vec::new();

    while let Some(field) = mp
        .next_field()
        .await
        .map_err(|e| GatewayError::Config(format!("Multipart read error: {e}")))?
    {
        let part = field
            .bytes()
            .await
            .map_err(|e| GatewayError::Config(format!("Failed to read part: {e}")))?;

        let data = parse_part(part)
            .map_err(|e| GatewayError::DicomParse(format!("Not a valid DICOM file: {e}")))?;
        let (study_instance_uid, series_instance_uid) =
            extract_transfer_uids(
                &data.payload.head(crate::dimse::scp::pdu::TRANSFER_UID_PROBE).unwrap_or_default(),
                &data.transfer_syntax,
            );

        instances.push(StowInstance { data, study_instance_uid, series_instance_uid });
    }

    Ok(instances)
}

// ─── Route handler ────────────────────────────────────────────────────────────

/// `POST /dicomweb/studies`
pub async fn store_instances(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    info!("STOW-RS: store instances");
    let meter = meter_of(meter);

    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());

    let content_type = match headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        Some(ct) => ct.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing Content-Type header").into_response(),
    };

    // The body is parsed as it arrives, so this is the upload.
    let receiving = Instant::now();
    let parsed = parse_instances(&content_type, body).await;
    meter.add_receive(receiving.elapsed());
    let instances = match parsed {
        Ok(i) if i.is_empty() => {
            return (StatusCode::BAD_REQUEST, "No DICOM instances found in request body")
                .into_response()
        }
        Ok(i) => i,
        Err(e) => {
            error!(error = %e, "Failed to parse STOW-RS request body");
            return e.into_response();
        }
    };

    info!(count = instances.len(), "Parsed {} DICOM instances for STOW-RS", instances.len());

    let mut succeeded: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    // One logical batch: the DIMSE backend delivers all instances over a
    // single association instead of one association per instance.
    let mut datas = Vec::with_capacity(instances.len());
    let mut uid_pairs = Vec::with_capacity(instances.len());
    for StowInstance { data, study_instance_uid, series_instance_uid } in instances {
        datas.push(data);
        uid_pairs.push((study_instance_uid, series_instance_uid));
    }
    let outcomes = meter.backend(state.backend.store_batch(&datas, token)).await;

    for ((data, (study_instance_uid, series_instance_uid)), outcome) in
        datas.into_iter().zip(uid_pairs).zip(outcomes)
    {
        match outcome {
            Ok(()) => {
                info!(sop_instance = %data.sop_instance_uid, "STOW-RS: stored instance");
                meter.instance(&data.sop_class_uid, &data.sop_instance_uid);
                meter.bytes(data.payload.len());
                state.gateway.emit_subscription_event(SubscriptionEvent {
                    study_uid:  study_instance_uid.clone(),
                    series_uid: series_instance_uid.clone(),
                    sop_uid:    data.sop_instance_uid.clone(),
                });
                state.gateway.push_incoming(TransferEntry {
                    seq: state.gateway.next_seq(),
                    sop_instance_uid: data.sop_instance_uid.clone(),
                    sop_class_uid: data.sop_class_uid,
                    study_instance_uid,
                    series_instance_uid,
                    peer_aet: String::new(),
                    peer_addr: peer_addr.clone(),
                    incoming: true,
                    protocol: TransferProtocol::DicomWeb,
                    time: SystemTime::now(),
                });
                succeeded.push(data.sop_instance_uid);
            }
            Err(e) => {
                warn!(sop_instance = %data.sop_instance_uid, error = %e, "STOW-RS: failed to store instance");
                failed.push(data.sop_instance_uid);
            }
        }
    }

    let status = if failed.is_empty() {
        StatusCode::OK
    } else if succeeded.is_empty() {
        StatusCode::CONFLICT
    } else {
        StatusCode::ACCEPTED
    };
    (status, Json(serde_json::json!({ "succeeded": succeeded, "failed": failed }))).into_response()
}
