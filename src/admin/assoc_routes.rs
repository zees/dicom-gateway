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
//! The Associations tab's detail view: what one inbound association
//! negotiated, fetched on demand so the live snapshot stays small.

use std::time::Instant;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use serde::Serialize;

use super::server::{sop_class_name, AdminState, ApiError};
use crate::tui::state::{prune_closed, AssocDetails, ScpOp};

#[derive(Debug, Serialize)]
pub(super) struct AssocDetailDto {
    id: u64,
    peer_aet: String,
    peer_addr: String,
    open: bool,
    /// Open so far, or in total once closed.
    duration_ms: u64,
    closed_ago_ms: Option<u64>,
    /// The operation in progress while open, the last one carried once closed.
    op: &'static str,
    ops: u32,
    /// Absent when the association never got past negotiation.
    negotiation: Option<NegotiationDto>,
}

#[derive(Debug, Serialize)]
struct NegotiationDto {
    called_aet: String,
    tls: bool,
    requestor_max_pdu: u32,
    acceptor_max_pdu: u32,
    user_identity: Option<&'static str>,
    contexts: Vec<ContextDto>,
    roles: Vec<RoleDto>,
}

#[derive(Debug, Serialize)]
struct ContextDto {
    id: u8,
    abstract_syntax: String,
    abstract_syntax_name: String,
    transfer_syntax: Option<String>,
    transfer_syntax_name: Option<String>,
    result: &'static str,
}

#[derive(Debug, Serialize)]
struct RoleDto {
    uid: String,
    name: String,
    scu: bool,
    scp: bool,
}

/// `GET /api/assocs/{id}`: an open association, or one closed within the
/// retention window.
pub(super) async fn api_assoc(
    State(state): State<AdminState>,
    Path(id): Path<u64>,
) -> Result<Json<AssocDetailDto>, ApiError> {
    let gateway = &state.gateway;
    let now = Instant::now();

    let open = {
        let g = gateway.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
        g.iter().find(|e| e.id == id).map(|e| AssocDetailDto {
            id,
            peer_aet: e.peer_aet.clone(),
            peer_addr: e.peer_addr.clone(),
            open: true,
            duration_ms: now.saturating_duration_since(e.started).as_millis() as u64,
            closed_ago_ms: None,
            op: op_id(&e.op),
            ops: e.ops,
            negotiation: e.details.as_deref().map(negotiation_dto),
        })
    };
    if let Some(dto) = open {
        return Ok(Json(dto));
    }

    let mut closed = gateway.closed_scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
    prune_closed(&mut closed, now);
    closed
        .iter()
        .find(|c| c.id == id)
        .map(|c| AssocDetailDto {
            id,
            peer_aet: c.peer_aet.clone(),
            peer_addr: c.peer_addr.clone(),
            open: false,
            duration_ms: c.duration.as_millis() as u64,
            closed_ago_ms: Some(now.saturating_duration_since(c.closed).as_millis() as u64),
            op: op_id(&c.last_op),
            ops: c.ops,
            negotiation: c.details.as_deref().map(negotiation_dto),
        })
        .map(Json)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "association no longer listed"))
}

/// Same ids as the snapshot's `ScpOpDto`, so the page labels both alike.
fn op_id(op: &ScpOp) -> &'static str {
    match op {
        ScpOp::Idle => "idle",
        ScpOp::CFind => "c_find",
        ScpOp::CGet => "c_get",
        ScpOp::CMove => "c_move",
        ScpOp::CStore => "c_store",
        ScpOp::CEcho => "c_echo",
    }
}

fn negotiation_dto(d: &AssocDetails) -> NegotiationDto {
    NegotiationDto {
        called_aet: d.called_aet.clone(),
        tls: d.tls,
        requestor_max_pdu: d.requestor_max_pdu,
        acceptor_max_pdu: d.acceptor_max_pdu,
        user_identity: d.user_identity,
        contexts: d
            .contexts
            .iter()
            .map(|c| ContextDto {
                id: c.id,
                abstract_syntax: c.abstract_syntax.clone(),
                abstract_syntax_name: sop_class_name(&c.abstract_syntax),
                transfer_syntax_name: c.transfer_syntax.as_deref().map(transfer_syntax_name),
                transfer_syntax: c.transfer_syntax.clone(),
                result: c.result,
            })
            .collect(),
        roles: d
            .roles
            .iter()
            .map(|r| RoleDto {
                uid: r.sop_class_uid.clone(),
                name: sop_class_name(&r.sop_class_uid),
                scu: r.scu,
                scp: r.scp,
            })
            .collect(),
    }
}

/// Standard name of a transfer syntax; empty when the registry does not know it.
pub(super) fn transfer_syntax_name(uid: &str) -> String {
    TransferSyntaxRegistry
        .get(uid)
        .map(|ts| ts.name().to_string())
        .unwrap_or_default()
}
