/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! This is a free function rather than a method on `BackendTrait` because
//! SEND-RS delivery is transport logic that does not belong in the backend
//! abstraction. Semantically C-MOVE and SEND-RS are equivalent (both push
//! instances matching a scope to a destination); the difference here is
//! structural: SEND-RS must report per-instance progress counters
//! (completed / failed / remaining) back to polling clients, so the find step
//! and the retrieve-per-instance loop must be explicit and separate.

use tracing::{info, warn};

use crate::{
    backend::{Backend, BackendTrait, FindQuery, InstanceId, SendResult, SendStatus},
    dicomweb::client::stow::StowClient,
};

/// Execute a SEND-RS transaction: find all matching instances, retrieve each one,
/// and store it at `destination` via STOW-RS.
///
/// `on_progress` is called after every instance with the current `SendResult`
/// so the caller can persist running counters.
pub async fn execute_send(
    backend: &Backend,
    stow: &StowClient,
    query: &FindQuery,
    token: Option<&str>,
    mut on_progress: impl FnMut(SendResult),
) -> SendResult {
    // ── 1. Find matching instances ─────────────────────────────────────────────
    let matches = match backend.find(query, token).await {
        Ok(m) => m,
        Err(e) => {
            warn!(error = %e, "SEND-RS: find failed");
            return SendResult { status: SendStatus::Failure, ..Default::default() };
        }
    };

    let total = matches.len() as u16;
    info!(count = total, "SEND-RS: found {} instances to send", total);

    let mut result = SendResult {
        status:    SendStatus::Pending,
        remaining: total,
        ..Default::default()
    };

    // ── 2. Retrieve and deliver each instance ──────────────────────────────────
    for obj in &matches {
        use dicom_core::Tag;
        const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
        const SERIES_UID: Tag = Tag(0x0020, 0x000E);
        const SOP_UID:    Tag = Tag(0x0008, 0x0018);

        let study_uid = obj.element_opt(STUDY_UID)
            .ok().flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let series_uid = obj.element_opt(SERIES_UID)
            .ok().flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let sop_uid = obj.element_opt(SOP_UID)
            .ok().flatten()
            .and_then(|e| e.to_str().ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if study_uid.is_empty() || series_uid.is_empty() || sop_uid.is_empty() {
            warn!("SEND-RS: match missing UID(s), skipping");
            result.failed   += 1;
            result.remaining = result.remaining.saturating_sub(1);
            if !sop_uid.is_empty() { result.failed_uids.push(sop_uid); }
            on_progress(result.clone());
            continue;
        }

        let id = InstanceId::Instance {
            study_uid:  study_uid.clone(),
            series_uid: series_uid.clone(),
            sop_uid:    sop_uid.clone(),
        };

        // Retrieve
        let mut rx = match backend.retrieve(&id, token).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(sop = %sop_uid, error = %e, "SEND-RS: retrieve failed");
                result.failed   += 1;
                result.remaining = result.remaining.saturating_sub(1);
                result.failed_uids.push(sop_uid);
                on_progress(result.clone());
                continue;
            }
        };

        // Deliver
        let mut instance_ok = false;
        while let Some(chunk) = rx.recv().await {
            match chunk {
                Ok(data) => {
                    match stow.store_instance(&data.bytes, token).await {
                        Ok(()) => {
                            info!(sop = %sop_uid, "SEND-RS: delivered instance");
                            instance_ok = true;
                        }
                        Err(e) => {
                            warn!(sop = %sop_uid, error = %e, "SEND-RS: STOW delivery failed");
                        }
                    }
                }
                Err(e) => {
                    warn!(sop = %sop_uid, error = %e, "SEND-RS: retrieve stream error");
                }
            }
        }

        result.remaining = result.remaining.saturating_sub(1);
        if instance_ok {
            result.completed += 1;
        } else {
            result.failed += 1;
            result.failed_uids.push(sop_uid);
        }

        on_progress(result.clone());
    }

    // ── 3. Determine terminal status ───────────────────────────────────────────
    // "find returned no matches" is Failure, not Success (Supplement 248 Table @.1-1).
    result.status = if result.completed > 0 && result.failed == 0 && result.warning == 0 {
        SendStatus::Success
    } else if result.completed > 0 {
        SendStatus::Warning
    } else {
        SendStatus::Failure
    };

    result
}
