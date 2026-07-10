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

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    body::Bytes,
    extract::{ConnectInfo, Extension, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_object::from_reader;
use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
use futures_util::stream::once;
use tracing::{error, info, warn};

use crate::{
    backend::{BackendTrait, InstanceData},
    dicomweb::server::auth::AuthToken,
    error::GatewayError,
    tui::state::{SubscriptionEvent, TransferEntry, TransferProtocol},
    AppState,
};

struct StowInstance {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    transfer_syntax_uid: String,
    dataset_bytes: Vec<u8>,
}

async fn parse_instances(
    content_type: &str,
    body: Bytes,
) -> Result<Vec<StowInstance>, GatewayError> {
    use dicom_core::Tag;
    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);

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

    let stream = once(async move { Ok::<Bytes, std::io::Error>(body) });
    let mut mp = multer::Multipart::new(stream, boundary);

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

        let dicom_obj = from_reader(Cursor::new(&part))
            .map_err(|e| GatewayError::DicomParse(format!("Not a valid DICOM file: {e}")))?;

        let sop_class = dicom_obj
            .meta()
            .media_storage_sop_class_uid()
            .trim_end_matches('\0')
            .to_string();
        let sop_instance = dicom_obj
            .meta()
            .media_storage_sop_instance_uid()
            .trim_end_matches('\0')
            .to_string();

        let inner = dicom_obj.into_inner();
        let study = inner.element_opt(STUDY_UID)
            .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
            .unwrap_or_default();
        let series = inner.element_opt(SERIES_UID)
            .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
            .unwrap_or_default();

        let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut dataset_bytes = Vec::new();
        inner
            .write_dataset_with_ts(&mut dataset_bytes, &ts)
            .map_err(|e| GatewayError::DicomParse(format!("Failed to encode dataset: {e}")))?;

        instances.push(StowInstance {
            sop_class_uid: sop_class,
            sop_instance_uid: sop_instance,
            study_instance_uid: study,
            series_instance_uid: series,
            transfer_syntax_uid: EXPLICIT_VR_LITTLE_ENDIAN.uid().to_string(),
            dataset_bytes,
        });
    }

    Ok(instances)
}

// ─── Route handler ────────────────────────────────────────────────────────────

/// `POST /dicomweb/studies`
pub async fn store_instances(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    info!("STOW-RS: store instances");

    let peer_addr = addr.to_string();
    let token = auth.as_ref().map(|t| t.0.as_str());

    let content_type = match headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        Some(ct) => ct.to_string(),
        None => return (StatusCode::BAD_REQUEST, "Missing Content-Type header").into_response(),
    };

    let instances = match parse_instances(&content_type, body).await {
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

    for instance in instances {
        let data = InstanceData {
            sop_class_uid: instance.sop_class_uid.clone(),
            sop_instance_uid: instance.sop_instance_uid.clone(),
            transfer_syntax: instance.transfer_syntax_uid,
            bytes: instance.dataset_bytes.into(),
        };
        match state.backend.store(&data, token).await {
            Ok(()) => {
                info!(sop_instance = %instance.sop_instance_uid, "STOW-RS: stored instance");
                state.gateway.emit_subscription_event(SubscriptionEvent {
                    study_uid:  instance.study_instance_uid.clone(),
                    series_uid: instance.series_instance_uid.clone(),
                    sop_uid:    instance.sop_instance_uid.clone(),
                });
                state.gateway.push_incoming(TransferEntry {
                    seq: state.gateway.next_seq(),
                    sop_instance_uid: instance.sop_instance_uid.clone(),
                    sop_class_uid: instance.sop_class_uid,
                    study_instance_uid: instance.study_instance_uid,
                    series_instance_uid: instance.series_instance_uid,
                    peer_aet: String::new(),
                    peer_addr: peer_addr.clone(),
                    incoming: true,
                    protocol: TransferProtocol::DicomWeb,
                    time: SystemTime::now(),
                });
                succeeded.push(instance.sop_instance_uid);
            }
            Err(e) => {
                warn!(sop_instance = %instance.sop_instance_uid, error = %e, "STOW-RS: failed to store instance");
                failed.push(instance.sop_instance_uid);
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
