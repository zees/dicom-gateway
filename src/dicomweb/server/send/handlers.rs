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
//! Axum handlers for SEND-RS (Supplement 248).
//!
//! POST  /studies/send-requests/{tx_uid}
//! GET   /studies/send-requests/{tx_uid}
//! POST  /studies/{study_uid}/series/send-requests/{tx_uid}
//! GET   /studies/{study_uid}/series/send-requests/{tx_uid}
//! POST  /studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}
//! GET   /studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}

use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Extension, Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
use serde::Deserialize;
use tracing::{error, info};

use crate::{
    app_state::AppState,
    audit::context::{url_node, Parties},
    backend::{FindQuery, SendResult, SendStatus},
    dicomweb::{
        client::stow::StowClient,
        server::{
            auth::{audit_parties, AuthToken, VerifiedIdentity},
            qido::params::{
                build_instance_identifier, build_series_identifier, build_study_identifier,
                InstanceQueryParams, SeriesQueryParams, StudyQueryParams,
            },
        },
    },
    dimse::scp::mapping::query_level,
    perf::{OpDone, OpKind, OpMeter, Outcome},
};
use super::{execute::execute_send, response::send_result_to_dicom_json};

// ── Shared query params ────────────────────────────────────────────────────────

/// The `destination` query parameter, required on POST.
#[derive(Debug, Deserialize)]
pub struct DestinationParam {
    pub destination: Option<String>,
}

// ── Response helpers ───────────────────────────────────────────────────────────

fn dicom_json_send_response(result: &SendResult, is_pending: bool) -> Response {
    let status = if is_pending { StatusCode::ACCEPTED } else { StatusCode::OK };
    let body = send_result_to_dicom_json(result);
    let mut resp = (
        status,
        [(header::CONTENT_TYPE, "application/dicom+json")],
        Json(body),
    )
        .into_response();
    if is_pending {
        resp.headers_mut().insert(
            header::RETRY_AFTER,
            "30".parse().expect("static value"),
        );
    }
    resp
}

fn build_find_query(identifier_bytes: Vec<u8>) -> Option<FindQuery> {
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let identifier = InMemDicomObject::read_dataset_with_ts(
        Cursor::new(&identifier_bytes), &ts,
    ).ok()?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    Some(FindQuery { level, identifier, max_results: None })
}

// ── POST helper ───────────────────────────────────────────────────────────────

/// Shared logic for all POST /…/send-requests/{tx_uid} handlers.
async fn handle_post_send(
    state: Arc<AppState>,
    tx_uid: String,
    destination: Option<String>,
    token: Option<String>,
    identifier_bytes: Vec<u8>,
    parties: Option<Parties>,
    headers: &HeaderMap,
) -> Response {
    // What gets measured is the transaction, not this POST: its clock starts
    // here and stops when the background delivery has finished.
    let meter = OpMeter::start();

    // 1. Validate destination URL.
    let destination_url = match destination {
        Some(d) if !d.is_empty() => d,
        _ => {
            return (StatusCode::BAD_REQUEST, "Missing required query parameter: destination")
                .into_response();
        }
    };
    // The destination is a third node, named by the caller.
    let audit = parties.map(|p| p.outbound(Some(url_node(&destination_url))));

    // 2. Check for duplicate transaction UID (409 Conflict if still alive).
    {
        let map = state.send_requests.read().await;
        if let Some(existing) = map.get(&tx_uid) {
            let expired = existing.created_at.elapsed().as_secs() >= state.send_request_ttl_secs;
            if !expired {
                return (
                    StatusCode::CONFLICT,
                    format!("Transaction UID {tx_uid} already exists"),
                )
                    .into_response();
            }
        }
    }

    // 3. Build the find query.
    let query = match build_find_query(identifier_bytes) {
        Some(q) => q,
        None => {
            return (StatusCode::BAD_REQUEST, "Failed to build DICOM query identifier")
                .into_response();
        }
    };

    // 4. Build StowClient for the destination.
    let stow = match StowClient::new_with_base_url(&destination_url) {
        Ok(s) => s,
        Err(e) => {
            error!(error = %e, destination = %destination_url, "SEND-RS: failed to build STOW client");
            return (StatusCode::BAD_REQUEST, format!("Invalid destination URL: {e}"))
                .into_response();
        }
    };

    // 5. Estimate instance count (use 0 as unknown — remaining will update as we go).
    state.register_send(tx_uid.clone(), 0).await;

    // 6. Spawn background task.
    state.gateway.perf.trace(&meter, OpKind::SendRs, Some(headers));
    let state_clone = Arc::clone(&state);
    let tx_uid_clone = tx_uid.clone();
    // The client is told 202, so a stop waits for the delivery.
    let job = state.gateway.shutdown.jobs.begin(format!("SEND-RS {tx_uid}"));
    tokio::spawn(async move {
        info!(tx_uid = %tx_uid_clone, destination = %destination_url, "SEND-RS: starting transaction");
        let backend = Arc::clone(&state_clone.backend);
        let result = execute_send(
            backend.as_ref(),
            &stow,
            &query,
            token.as_deref(),
            &meter,
            audit,
            |progress| {
                let state = Arc::clone(&state_clone);
                let uid = tx_uid_clone.clone();
                // Fire-and-forget update — we're inside a sync closure from execute_send.
                // Use try_write so we don't block; if the lock is busy, the next update will
                // carry the latest counters anyway.
                if let Ok(mut map) = state.send_requests.try_write()
                    && let Some(entry) = map.get_mut(&uid) {
                        let finished = progress.status != SendStatus::Pending;
                        entry.result   = progress;
                        entry.finished = finished;
                    }
            },
        )
        .await;

        let outcome = match result.status {
            SendStatus::Success => Outcome::Success,
            SendStatus::Warning => Outcome::Warning,
            SendStatus::Pending | SendStatus::Failure => Outcome::Failure,
        };
        state_clone.gateway.perf.record_op(&meter, OpDone {
            kind: OpKind::SendRs,
            outcome,
            status: None,
            via: state_clone.backend.label(),
            peer: destination_url.clone(),
            assoc_id: None,
        });

        // Persist terminal result.
        state_clone.update_send(&tx_uid_clone, result).await;
        info!(tx_uid = %tx_uid_clone, "SEND-RS: transaction complete");
        drop(job);
    });

    // 7. Return 202 Accepted with initial pending payload.
    let pending = SendResult::default();
    dicom_json_send_response(&pending, true)
}

// ── GET helper ────────────────────────────────────────────────────────────────

async fn handle_get_send(state: Arc<AppState>, tx_uid: String) -> Response {
    let map = state.send_requests.read().await;
    match map.get(&tx_uid) {
        None => (StatusCode::NOT_FOUND, format!("Transaction {tx_uid} not found")).into_response(),
        Some(entry) => {
            let elapsed = entry.created_at.elapsed().as_secs();
            let ttl     = state.send_request_ttl_secs;
            if entry.finished && elapsed >= ttl {
                return (StatusCode::GONE, format!("Transaction {tx_uid} has expired")).into_response();
            }
            let is_pending = entry.result.status == SendStatus::Pending;
            dicom_json_send_response(&entry.result, is_pending)
        }
    }
}

// ── Route handlers — studies scope ───────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn send_studies(
    State(state): State<Arc<AppState>>,
    Path(tx_uid): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    headers: HeaderMap,
    Query(dest): Query<DestinationParam>,
    Query(params): Query<StudyQueryParams>,
) -> Response {
    let token = auth.map(|t| t.0);
    let parties = audit_parties(&state, &addr, identity, token.as_deref());
    let identifier_bytes = build_study_identifier(&params);
    handle_post_send(state, tx_uid, dest.destination, token, identifier_bytes, parties, &headers).await
}

pub async fn check_send_studies(
    State(state): State<Arc<AppState>>,
    Path(tx_uid): Path<String>,
    Extension(_auth): Extension<Option<AuthToken>>,
) -> Response {
    handle_get_send(state, tx_uid).await
}

// ── Route handlers — series scope ─────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn send_series_in_study(
    State(state): State<Arc<AppState>>,
    Path((study_uid, tx_uid)): Path<(String, String)>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    headers: HeaderMap,
    Query(dest): Query<DestinationParam>,
    Query(params): Query<SeriesQueryParams>,
) -> Response {
    let token = auth.map(|t| t.0);
    let parties = audit_parties(&state, &addr, identity, token.as_deref());
    let identifier_bytes = build_series_identifier(&study_uid, &params);
    handle_post_send(state, tx_uid, dest.destination, token, identifier_bytes, parties, &headers).await
}

pub async fn check_send_series_in_study(
    State(state): State<Arc<AppState>>,
    Path((_study_uid, tx_uid)): Path<(String, String)>,
    Extension(_auth): Extension<Option<AuthToken>>,
) -> Response {
    handle_get_send(state, tx_uid).await
}

// ── Route handlers — instances scope ─────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn send_instances_in_series(
    State(state): State<Arc<AppState>>,
    Path((study_uid, series_uid, tx_uid)): Path<(String, String, String)>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    headers: HeaderMap,
    Query(dest): Query<DestinationParam>,
    Query(params): Query<InstanceQueryParams>,
) -> Response {
    let token = auth.map(|t| t.0);
    let parties = audit_parties(&state, &addr, identity, token.as_deref());
    let identifier_bytes = build_instance_identifier(&study_uid, &series_uid, &params);
    handle_post_send(state, tx_uid, dest.destination, token, identifier_bytes, parties, &headers).await
}

pub async fn check_send_instances_in_series(
    State(state): State<Arc<AppState>>,
    Path((_study_uid, _series_uid, tx_uid)): Path<(String, String, String)>,
    Extension(_auth): Extension<Option<AuthToken>>,
) -> Response {
    handle_get_send(state, tx_uid).await
}
