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
//! Axum route handlers for the **non-standard** DELETE extension (not part of
//! PS3.18): removing a study, series, or instance from the local archive.
//! Gated by `[archive] allow_delete`; other backends do not support it.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Extension, Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Json, Response},
};
use tracing::{error, info};

use crate::{
    audit::{context::{archived_study, Parties}, DataAction, Outcome},
    backend::{Backend, BackendTrait, InstanceId},
    dicomweb::server::auth::{audit_parties, AuthToken, VerifiedIdentity},
    dicomweb::server::perf::meter_of,
    error::GatewayError,
    perf::OpMeter,
    AppState,
};

/// Drive a delete to its response: 200 + `{"deleted": n}`, 404 when nothing
/// matched, 405 when deletion is disabled or unsupported by the backend.
async fn delete_response(
    state: Arc<AppState>,
    peer_addr: String,
    token: Option<&str>,
    id: InstanceId,
    meter: OpMeter,
    audit: Option<Parties>,
) -> Response {
    if !state.allow_delete {
        return method_not_allowed(&state);
    }
    meter.scope_id(&id);
    // Named before it goes: afterwards the index no longer knows the patient.
    let study = match (&audit, state.backend.as_ref()) {
        (Some(_), Backend::LocalArchive(store)) => {
            Some(tokio::task::block_in_place(|| archived_study(store, study_of(&id))))
        }
        _ => None,
    };
    let record = |outcome| {
        if let (Some(parties), Some(ctx), Some(study)) = (&audit, state.gateway.audit(), &study) {
            ctx.accessed(parties.caller().clone(), DataAction::Delete, outcome, vec![study.clone()]);
        }
    };
    match meter.backend(state.backend.delete(&id, token)).await {
        Ok(Some(0)) => (StatusCode::NOT_FOUND, "No matching instances").into_response(),
        Ok(Some(deleted)) => {
            meter.instances(deleted as u64);
            info!(peer = %peer_addr, deleted, "DELETE: instances removed from archive");
            record(Outcome::Success);
            Json(serde_json::json!({ "deleted": deleted })).into_response()
        }
        Ok(None) => method_not_allowed(&state),
        Err(e) => {
            error!(peer = %peer_addr, error = %e, "DELETE failed");
            record(Outcome::SeriousFailure);
            GatewayError::Config(e.to_string()).into_response()
        }
    }
}

fn study_of(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid } | InstanceId::Series { study_uid, .. } | InstanceId::Instance { study_uid, .. } => {
            study_uid
        }
    }
}

fn method_not_allowed(state: &AppState) -> Response {
    // WADO-RS may be switched off too, leaving OPTIONS alone.
    let allow = crate::dicomweb::server::http::handlers::allow(
        state,
        &[("GET", Some(crate::config::DicomWebService::Wado))],
    );
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, allow)],
        "DELETE is not enabled (local archive backend with allow_delete only)",
    )
        .into_response()
}

// ─── Route handlers ───────────────────────────────────────────────────────────

pub async fn delete_study(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "DELETE (non-standard): delete study");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Study { study_uid };
    delete_response(state, addr.to_string(), token, id, meter_of(meter), audit).await
}

pub async fn delete_series(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "DELETE (non-standard): delete series");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Series { study_uid, series_uid };
    delete_response(state, addr.to_string(), token, id, meter_of(meter), audit).await
}

pub async fn delete_instance(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid,
          "DELETE (non-standard): delete instance");
    let token = auth.as_ref().map(|t| t.0.as_str());
    let audit = audit_parties(&state, &addr, identity, token);
    let id = InstanceId::Instance { study_uid, series_uid, sop_uid };
    delete_response(state, addr.to_string(), token, id, meter_of(meter), audit).await
}
