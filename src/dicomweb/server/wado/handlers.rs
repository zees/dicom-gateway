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

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::SystemTime;

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
};
use std::pin::Pin;

use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
use tracing::{error, info};

use crate::{
    audit::context::{InstanceIds, Parties, TransferAudit},
    backend::{track_relay, BackendTrait, InstanceData, InstanceId},
    dicomweb::part10::instance_part10_header,
    dicomweb::server::auth::{audit_parties, AuthToken, VerifiedIdentity},
    dimse::scp::pdu::instance_ids,
    dicomweb::server::perf::meter_of,
    error::GatewayError,
    perf::OpMeter,
    tui::state::{TransferEntry, TransferProtocol},
    AppState,
};

const BOUNDARY: &str = "DICOMwebGatewayBoundary";

// ─── Streaming multipart response ────────────────────────────────────────────

type PartStream = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

/// One multipart part: part and Part-10 headers, the dataset, CRLF. An
/// in-memory dataset shares its buffer with the backend; a file-backed one is
/// read from its file while the response is sent.
fn instance_part(instance: &InstanceData) -> anyhow::Result<PartStream> {
    let p10_header = instance_part10_header(instance)?;
    let mut head = format!(
        "--{BOUNDARY}\r\nContent-Type: application/dicom\r\nContent-Length: {}\r\n\r\n",
        p10_header.len() as u64 + instance.payload.len()
    )
    .into_bytes();
    head.extend_from_slice(&p10_header);
    Ok(Box::pin(
        stream::iter([Ok(Bytes::from(head))])
            .chain(instance.payload.stream())
            .chain(stream::iter([Ok(Bytes::from_static(b"\r\n"))])),
    ))
}

/// Drive a retrieve to a WADO-RS response.
///
/// The first instance is awaited before a status code is committed (`None`
/// → 204, first error → error response); every further instance is streamed
/// into the body as it arrives from the backend, so time-to-first-byte is
/// one instance, not the whole transfer. A mid-stream error can no longer
/// change the status code — it is logged and the body is truncated *without*
/// the closing delimiter, which multipart consumers detect as an incomplete
/// response.
///
/// `audit` records each instance as its part is built; the records are
/// complete with the closing delimiter, so a truncated or abandoned response
/// is recorded as a serious failure. A retrieve answered from the retrieve
/// cache has no backend leg.
#[allow(clippy::too_many_arguments)]
async fn retrieve_response(
    state: Arc<AppState>,
    peer_addr: String,
    token: Option<&str>,
    id: InstanceId,
    study_uid: String,
    series_uid: String,
    meter: OpMeter,
    audit: Option<Parties>,
) -> Response {
    if !state.encoding.binary() {
        return (
            StatusCode::NOT_ACCEPTABLE,
            "This frontend serves DICOM JSON only: ask for …/metadata and the bulk data it names\n",
        )
            .into_response();
    }
    meter.scope_id(&id);
    let options = crate::backend::RetrieveOptions { from_cache: true, ..Default::default() };
    let (retrieved, relayed) = track_relay(meter.backend(state.backend.retrieve(&id, token, &options))).await;
    let audit = audit.map(|parties| parties.outbound(None));
    let failed = |audit: &Option<TransferAudit>| {
        if let Some(audit) = audit {
            audit.add(&InstanceIds::study(&study_uid), "", Some(false), relayed.then_some(false));
            audit.complete();
        }
    };
    let mut rx = match retrieved {
        Ok(rx) => rx,
        Err(e) => {
            error!(error = %e, "WADO-RS retrieve failed");
            failed(&audit);
            return GatewayError::from_backend(e, state.backend.is_relay()).into_response();
        }
    };

    // Peek the first instance before committing the status code.
    let first = match meter.backend(rx.recv()).await {
        None => return StatusCode::NO_CONTENT.into_response(),
        Some(Err(e)) => {
            error!(error = %e, "WADO-RS retrieve failed");
            failed(&audit);
            return GatewayError::from_backend(e, state.backend.is_relay()).into_response();
        }
        Some(Ok(instance)) => instance,
    };

    enum BodyState {
        Next(Option<InstanceData>),
        Done,
    }

    let ctx = (state, study_uid, series_uid, peer_addr, meter, audit, relayed);
    let body_stream = futures_util::stream::unfold(
        (BodyState::Next(Some(first)), rx, ctx),
        |(body_state, mut rx, ctx)| async move {
            let part: PartStream;
            let next_state = match body_state {
                BodyState::Done => return None,
                BodyState::Next(pending) => {
                    let instance = match pending {
                        Some(i) => Some(i),
                        None => match ctx.4.backend(rx.recv()).await {
                            Some(Ok(i)) => Some(i),
                            Some(Err(e)) => {
                                // Headers already sent: log and truncate the
                                // body (no closing delimiter).
                                error!(error = %e, "WADO-RS retrieve stream error; truncating response");
                                ctx.4.fail();
                                return None;
                            }
                            None => None,
                        },
                    };
                    match instance {
                        None => {
                            part = Box::pin(stream::iter([Ok(Bytes::from(format!("--{BOUNDARY}--\r\n")))]));
                            if let Some(audit) = &ctx.5 {
                                audit.complete();
                            }
                            BodyState::Done
                        }
                        Some(instance) => match instance_part(&instance) {
                            Ok(p) => {
                                record_wado_outgoing(&ctx.0, &instance, &ctx.1, &ctx.2, &ctx.3);
                                if let Some(audit) = &ctx.5 {
                                    let relayed = ctx.6.then_some(true);
                                    audit.add(&instance_ids(&instance), &instance.sop_class_uid, Some(true), relayed);
                                }
                                // Bytes are counted by the response body itself.
                                ctx.4.instance(&instance.sop_class_uid, &instance.sop_instance_uid);
                                // A file that fails to read mid-part ends the body
                                // there, like a backend error after the headers.
                                let meter = ctx.4.clone();
                                part = Box::pin(p.inspect_err(move |e| {
                                    error!(error = %e, "WADO-RS instance read failed; truncating response");
                                    meter.fail();
                                }));
                                BodyState::Next(None)
                            }
                            Err(e) => {
                                error!(error = %e, "WADO-RS part synthesis failed; truncating response");
                                ctx.4.fail();
                                return None;
                            }
                        },
                    }
                }
            };
            Some((part, (next_state, rx, ctx)))
        },
    )
    .flatten();

    let content_type =
        format!("multipart/related; type=\"application/dicom\"; boundary=\"{BOUNDARY}\"");
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from_stream(body_stream))
        .expect("static response parts are valid")
}

// ─── Outgoing transfer recording ─────────────────────────────────────────────

fn record_wado_outgoing(
    state: &AppState,
    result: &InstanceData,
    study_uid: &str,
    series_uid: &str,
    peer_addr: &str,
) {
    state.gateway.push_outgoing(TransferEntry {
        seq: 0, // numbered on push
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

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn retrieve_study(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "WADO-RS: retrieve study");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Study { study_uid: study_uid.clone() };
    retrieve_response(state, addr.to_string(), token, id, study_uid, String::new(), meter_of(meter), audit).await
}

pub async fn retrieve_series(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "WADO-RS: retrieve series");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Series { study_uid: study_uid.clone(), series_uid: series_uid.clone() };
    retrieve_response(state, addr.to_string(), token, id, study_uid, series_uid, meter_of(meter), audit).await
}

pub async fn retrieve_instance(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid, "WADO-RS: retrieve instance");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Instance {
        study_uid: study_uid.clone(),
        series_uid: series_uid.clone(),
        sop_uid,
    };
    retrieve_response(state, addr.to_string(), token, id, study_uid, series_uid, meter_of(meter), audit).await
}
