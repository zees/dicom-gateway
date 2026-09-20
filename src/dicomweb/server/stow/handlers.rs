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

use std::sync::{Mutex, PoisonError};

use tokio::sync::mpsc;

use crate::{
    backend::{BackendTrait, InstanceData, ReadAheadBudget, STREAM_BATCH},
    dicomweb::part10::parse_part,
    dicomweb::server::{auth::AuthToken, perf::meter_of},
    dimse::scp::pdu::extract_transfer_uids,
    perf::OpMeter,
    error::GatewayError,
    tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol},
    AppState,
};

/// What the transfer log, the subscription event and the response need about an
/// instance once its outcome is known. Kept in parse order, so the backend's
/// outcomes — which come back in the same order — pair up by index.
struct StowMeta {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    bytes: u64,
}

/// Parse the multipart body, handing each instance to `instances` as it arrives.
///
/// The body is parsed **as it arrives** and each instance goes to the backend
/// while the next is still being received, so a multi-gigabyte STOW-RS is never
/// buffered whole: `budget` bounds what is held between the parse and the store,
/// and the channel's depth bounds the rest.
///
/// Only the File Meta group of each part is decoded and the dataset bytes are
/// forwarded verbatim in their **original** transfer syntax (the backends
/// store/propose that syntax faithfully). Study/Series UIDs for the subscription
/// event and transfer log come from an early-terminating token read that stops
/// long before PixelData.
///
/// Returns the instances handed on.
async fn parse_instances(
    content_type: &str,
    body: Body,
    instances: mpsc::Sender<InstanceData>,
    metas: &Mutex<Vec<StowMeta>>,
    budget: &ReadAheadBudget,
) -> Result<usize, GatewayError> {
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
    let mut parsed = 0usize;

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

        // Held against the budget until the backend is done with it, so a client
        // uploading faster than the backend stores cannot grow the gateway.
        let bytes = data
            .payload
            .bytes()
            .map_err(|e| GatewayError::Config(format!("Failed to read part: {e}")))?;
        let data = InstanceData { payload: budget.admit(bytes).await.into(), ..data };

        // Before the send: an outcome must never arrive without its metadata.
        metas.lock().unwrap_or_else(PoisonError::into_inner).push(StowMeta {
            sop_class_uid: data.sop_class_uid.clone(),
            sop_instance_uid: data.sop_instance_uid.clone(),
            study_instance_uid,
            series_instance_uid,
            bytes: data.payload.len(),
        });
        parsed += 1;
        if instances.send(data).await.is_err() {
            break; // the backend stopped taking instances
        }
    }

    Ok(parsed)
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

    // Parsing, storing and collecting the outcomes all run at once: the first
    // C-STORE leaves the gateway while the client is still uploading.
    let (instances_tx, instances_rx) = mpsc::channel::<InstanceData>(1);
    let (outcomes_tx, mut outcomes_rx) = mpsc::channel::<anyhow::Result<()>>(STREAM_BATCH);
    let budget = ReadAheadBudget::new();
    let metas: Mutex<Vec<StowMeta>> = Mutex::new(Vec::new());

    let receive = async {
        let started = Instant::now();
        let parsed = parse_instances(&content_type, body, instances_tx, &metas, &budget).await;
        (parsed, started.elapsed())
    };
    let store = meter.backend(state.backend.store_stream(instances_rx, outcomes_tx, token));
    let collect = async {
        let mut outcomes = Vec::new();
        while let Some(outcome) = outcomes_rx.recv().await {
            outcomes.push(outcome);
        }
        outcomes
    };
    let ((parsed, receiving), (), outcomes) = tokio::join!(receive, store, collect);
    // Receiving and storing overlap, so this is the upload's own wall time and
    // the two together can cover more than the request took.
    meter.add_receive(receiving);

    let metas = metas.into_inner().unwrap_or_else(PoisonError::into_inner);
    match parsed {
        Ok(0) => {
            return (StatusCode::BAD_REQUEST, "No DICOM instances found in request body")
                .into_response()
        }
        // Nothing was stored before the body went wrong: the client hears about
        // the body, not about a partial store.
        Err(e) if outcomes.iter().all(|o| o.is_err()) => {
            error!(error = %e, "Failed to parse STOW-RS request body");
            return e.into_response();
        }
        Err(e) => warn!(error = %e, parsed = metas.len(),
                        "STOW-RS request body broke off after some instances were stored"),
        Ok(n) => info!(count = n, "Parsed {n} DICOM instances for STOW-RS"),
    }

    let mut succeeded: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();

    for (meta, outcome) in metas.into_iter().zip(outcomes) {
        let StowMeta {
            sop_class_uid,
            sop_instance_uid,
            study_instance_uid,
            series_instance_uid,
            bytes,
        } = meta;
        match outcome {
            Ok(()) => {
                info!(sop_instance = %sop_instance_uid, "STOW-RS: stored instance");
                meter.instance(&sop_class_uid, &sop_instance_uid);
                meter.bytes(bytes);
                state.gateway.emit_subscription_event(SubscriptionEvent {
                    study_uid: study_instance_uid.clone(),
                    series_uid: series_instance_uid.clone(),
                    sop_uid: sop_instance_uid.clone(),
                });
                state.gateway.push_incoming(TransferEntry {
                    seq: 0, // numbered on push
                    sop_instance_uid: sop_instance_uid.clone(),
                    sop_class_uid,
                    study_instance_uid,
                    series_instance_uid,
                    peer_aet: String::new(),
                    peer_addr: peer_addr.clone(),
                    incoming: true,
                    protocol: TransferProtocol::DicomWeb,
                    time: SystemTime::now(),
                });
                succeeded.push(sop_instance_uid);
            }
            Err(e) => {
                warn!(sop_instance = %sop_instance_uid, error = %e, "STOW-RS: failed to store instance");
                failed.push(sop_instance_uid);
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
