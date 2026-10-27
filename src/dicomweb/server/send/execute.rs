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
//! Core SEND-RS execution logic: find → retrieve → STOW to destination.
//!
//! SEND-RS and C-MOVE are semantically equivalent push operations.  The
//! structural difference — explicit find + per-instance retrieve loop — exists
//! solely because SEND-RS must report per-instance progress counters
//! (completed / failed / remaining) back to polling clients.  Both protocols
//! share the common `execute_push` pipeline in `crate::push`.

use tracing::warn;

use crate::{
    audit::context::TransferAudit,
    backend::{Backend, BackendTrait, FindQuery, SendResult, SendStatus},
    dicomweb::client::stow::StowClient,
    perf::OpMeter,
    push::{execute_push, PushDelivery},
};

/// Execute a SEND-RS transaction: find all matching instances, retrieve each
/// one, and deliver it to `stow` via STOW-RS.
///
/// `on_progress` is called after every instance with the current `SendResult`
/// so the caller can persist running counters; `meter` times the transaction;
/// `audit` records what was retrieved and delivered.
pub async fn execute_send(
    backend: &Backend,
    stow: &StowClient,
    query: &FindQuery,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
    on_progress: impl FnMut(SendResult) + Send,
) -> SendResult {
    let matches = match meter.backend(backend.find(query, token)).await {
        Ok(m) => m,
        Err(e) => {
            warn!(error = %e, "SEND-RS: find failed");
            return SendResult { status: SendStatus::Failure, ..Default::default() };
        }
    };

    execute_push(
        backend,
        &matches,
        &query.level,
        PushDelivery::StowRs { client: stow.clone() },
        token,
        meter,
        audit,
        on_progress,
    )
    .await
}
