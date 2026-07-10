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
//! Unified retrieve → deliver pipeline shared by SEND-RS and C-MOVE.
//!
//! `execute_push` drives one or more retrieve calls and delivers every returned
//! instance to the chosen `PushDelivery` target.  Callers supply the scope list:
//! for SEND-RS, this is the result of a prior `backend.find()`; for C-MOVE, it
//! is the single identifier dataset from the C-MOVE-RQ acting as a synthetic
//! one-element scope list.

use std::io::{Cursor, Read, Write};
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::anyhow;
use dicom_core::Tag;
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::association::CloseSocket;
use dicom_ul::ClientAssociation;
use tracing::{info, warn};

use crate::{
    backend::{Backend, BackendTrait, InstanceData, InstanceId, SendResult, SendStatus},
    config::DimseClientConfig,
    dicomweb::client::stow::StowClient,
    dimse::scu::{
        client::{
            establish_association_cstore, establish_association_cstore_tls,
            EXPLICIT_VR_LE,
        },
        cstore::execute_cstore,
    },
    tui::{state::{TransferEntry, TransferProtocol}, GatewayState},
};

const STUDY_UID_TAG:  Tag = Tag(0x0020, 0x000D);
const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
const SOP_UID_TAG:    Tag = Tag(0x0008, 0x0018);

// ── Delivery target ───────────────────────────────────────────────────────────

/// How retrieved instances should be forwarded to the remote destination.
#[allow(clippy::large_enum_variant)]
pub enum PushDelivery {
    /// Forward each instance to a DICOMweb STOW-RS endpoint.
    StowRs {
        client: StowClient,
    },
    /// Forward each instance to a DICOM destination via C-STORE.
    DimseCStore {
        cfg: DimseClientConfig,
        gateway: Arc<GatewayState>,
        /// `Some((aet, msg_id))` when acting as a C-MOVE SCP sub-operation;
        /// `None` for SEND-RS origin-server use.
        move_originator: Option<(String, u16)>,
        dest_aet: String,
        dest_addr: String,
    },
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Retrieve all instances in `matches` and deliver them via `delivery`.
///
/// `matches` is a slice of DICOM scope objects (from `backend.find()` or
/// synthesised from a C-MOVE identifier).  Each element drives one
/// `backend.retrieve()` call; the retrieve expands naturally to all instances
/// within that scope (Study / Series / Instance level).
///
/// `level` controls how `extract_scope` interprets each match object.
///
/// For STOW-RS delivery, instances are delivered immediately as they arrive
/// from each retrieve stream.  For DIMSE C-STORE delivery, all instances are
/// collected first so the exact SOP-class list is known for association
/// negotiation; the outbound connection is then opened only if there are
/// instances to deliver (an empty retrieve never opens a connection).
///
/// `on_progress` is called after every delivered (or failed) instance with the
/// current running counters.
pub async fn execute_push(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    delivery: PushDelivery,
    token: Option<&str>,
    mut on_progress: impl FnMut(SendResult) + Send,
) -> SendResult {
    let is_instance_level = matches!(level.to_ascii_uppercase().as_str(), "IMAGE" | "INSTANCE");
    let mut result = SendResult {
        status:    SendStatus::Pending,
        // For instance-level scopes we know the count upfront; otherwise unknown.
        remaining: if is_instance_level { matches.len() as u16 } else { 0 },
        ..Default::default()
    };

    match delivery {
        PushDelivery::StowRs { client } => {
            push_stow(backend, matches, level, &client, token, &mut result, &mut on_progress).await;
        }

        PushDelivery::DimseCStore { cfg, gateway, move_originator, dest_aet, dest_addr } => {
            // Phase 1: collect all instances (needed to know SOP classes for association
            // negotiation and to avoid opening a connection when nothing will be sent).
            let (instances, drain_failed) =
                drain_retrieves(backend, matches, level, token).await;
            result.failed += drain_failed;

            if instances.is_empty() {
                on_progress(result.clone());
            } else {
                // Build SOP-class list from the actual retrieved instances.
                let mut sop_pairs: Vec<(String, String)> = instances
                    .iter()
                    .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax.clone()))
                    .collect();
                sop_pairs.sort();
                sop_pairs.dedup();

                let n   = instances.len() as u16;
                let tok = token.map(String::from);
                let orig = move_originator.as_ref().map(|(a, m)| (a.as_str(), *m));

                // Phase 2: establish one C-STORE association, deliver all, release.
                // Each branch moves `instances` exactly once inside block_in_place.
                if cfg.use_tls_enabled() {
                    tokio::task::block_in_place(|| {
                        match establish_association_cstore_tls(&cfg, &sop_pairs, tok.as_deref()) {
                            Ok(assoc) => push_dimse(
                                instances, assoc,
                                &gateway, orig, &dest_aet, &dest_addr,
                                &mut result, &mut on_progress,
                            ),
                            Err(e) => {
                                warn!(error = %e, "execute_push: C-STORE TLS association failed");
                                result.failed += n;
                                on_progress(result.clone());
                            }
                        }
                    });
                } else {
                    tokio::task::block_in_place(|| {
                        match establish_association_cstore(&cfg, &sop_pairs, tok.as_deref()) {
                            Ok(assoc) => push_dimse(
                                instances, assoc,
                                &gateway, orig, &dest_aet, &dest_addr,
                                &mut result, &mut on_progress,
                            ),
                            Err(e) => {
                                warn!(error = %e, "execute_push: C-STORE association failed");
                                result.failed += n;
                                on_progress(result.clone());
                            }
                        }
                    });
                }
            }
        }
    }

    // Determine terminal status.  Empty find/retrieve → Failure (per Supplement 248).
    // C-MOVE callers apply their own status rules on top of the returned counters.
    result.status = if result.completed > 0 && result.failed == 0 && result.warning == 0 {
        SendStatus::Success
    } else if result.completed > 0 {
        SendStatus::Warning
    } else {
        SendStatus::Failure
    };

    result
}

// ── STOW-RS delivery ──────────────────────────────────────────────────────────

async fn push_stow(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    client: &StowClient,
    token: Option<&str>,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    for obj in matches {
        let scope = match extract_scope(obj, level) {
            Some(s) => s,
            None => {
                warn!("execute_push: match missing UIDs, skipping");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        let mut rx = match backend.retrieve(&scope, token).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(error = %e, "execute_push: retrieve failed");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        while let Some(chunk) = rx.recv().await {
            let data = match chunk {
                Ok(d) => d,
                Err(e) => {
                    warn!(error = %e, "execute_push: retrieve stream error");
                    result.failed += 1;
                    on_progress(result.clone());
                    continue;
                }
            };

            let sop = data.sop_instance_uid.clone();
            match client.store_instance(&data, token).await {
                Ok(()) => {
                    info!(sop = %sop, "execute_push: delivered via STOW-RS");
                    result.completed += 1;
                }
                Err(e) => {
                    warn!(sop = %sop, error = %e, "execute_push: STOW delivery failed");
                    result.failed += 1;
                    result.failed_uids.push(sop);
                }
            }
            result.remaining = result.remaining.saturating_sub(1);
            on_progress(result.clone());
        }
    }
}

// ── DIMSE C-STORE delivery ────────────────────────────────────────────────────

/// Collect all instances from all scope matches into a flat Vec.
/// Returns `(instances, failed_count)`.
async fn drain_retrieves(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    token: Option<&str>,
) -> (Vec<InstanceData>, u16) {
    let mut instances: Vec<InstanceData> = Vec::new();
    let mut failed: u16 = 0;

    for obj in matches {
        let scope = match extract_scope(obj, level) {
            Some(s) => s,
            None => {
                warn!("execute_push: match missing UIDs, skipping");
                failed += 1;
                continue;
            }
        };

        let mut rx = match backend.retrieve(&scope, token).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(error = %e, "execute_push: retrieve failed");
                failed += 1;
                continue;
            }
        };

        while let Some(chunk) = rx.recv().await {
            match chunk {
                Ok(data) => instances.push(data),
                Err(e) => {
                    warn!(error = %e, "execute_push: retrieve stream error");
                    failed += 1;
                }
            }
        }
    }

    (instances, failed)
}

/// Deliver pre-collected instances via C-STORE on an already-established association.
/// Runs inside `tokio::task::block_in_place` so it may call synchronous I/O.
#[allow(clippy::too_many_arguments)]
fn push_dimse<S: Read + Write + CloseSocket>(
    instances: Vec<InstanceData>,
    mut assoc: ClientAssociation<S>,
    gateway: &Arc<GatewayState>,
    move_originator: Option<(&str, u16)>,
    dest_aet: &str,
    dest_addr: &str,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    for (idx, data) in instances.into_iter().enumerate() {
        let sop_class = data.sop_class_uid;
        let sop_inst  = data.sop_instance_uid.clone();
        let data_ts   = data.transfer_syntax;
        let raw_bytes = data.bytes;

        // Extract study / series UIDs for TUI display (best-effort).
        let (study_uid, series_uid) = extract_study_series(&raw_bytes, &data_ts);

        // Look up the accepted presentation context for this SOP class.
        let pc_info = assoc.presentation_contexts().iter()
            .find(|pc| pc.abstract_syntax == sop_class)
            .map(|pc| (pc.id, pc.transfer_syntax.clone()));

        let (pc_id, negotiated_ts) = match pc_info {
            Some(info) => info,
            None => {
                warn!(sop_class = %sop_class, "execute_push: no accepted PC, skipping instance");
                result.failed += 1;
                result.failed_uids.push(sop_inst);
                on_progress(result.clone());
                continue;
            }
        };

        // Transcode bytes to the negotiated transfer syntax if necessary.
        let bytes = if data_ts == negotiated_ts {
            raw_bytes
        } else {
            match transcode_dataset(&raw_bytes, &data_ts, &negotiated_ts) {
                Ok(b) => b.into(),
                Err(e) => {
                    warn!(error = %e, sop = %sop_inst, "execute_push: transcode failed");
                    result.failed += 1;
                    result.failed_uids.push(sop_inst);
                    on_progress(result.clone());
                    continue;
                }
            }
        };

        let msg_id = (idx as u16).wrapping_add(1);

        match execute_cstore(
            &mut assoc, pc_id,
            &sop_class, &sop_inst,
            bytes, msg_id,
            move_originator,
        ) {
            Ok(()) => {
                info!(sop = %sop_inst, "execute_push: delivered via C-STORE");
                result.completed += 1;
                gateway.push_outgoing(TransferEntry {
                    seq: gateway.next_seq(),
                    sop_instance_uid: sop_inst,
                    sop_class_uid: sop_class,
                    study_instance_uid: study_uid,
                    series_instance_uid: series_uid,
                    peer_aet: dest_aet.to_string(),
                    peer_addr: dest_addr.to_string(),
                    incoming: false,
                    protocol: TransferProtocol::Dimse,
                    time: SystemTime::now(),
                });
            }
            Err(e) => {
                warn!(sop = %sop_inst, error = %e, "execute_push: C-STORE failed");
                result.failed += 1;
                result.failed_uids.push(sop_inst);
            }
        }

        result.remaining = result.remaining.saturating_sub(1);
        on_progress(result.clone());
    }

    let _ = assoc.release();
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn extract_scope(obj: &InMemDicomObject, level: &str) -> Option<InstanceId> {
    let study_uid = extract_uid(obj, STUDY_UID_TAG)?;
    match level.to_ascii_uppercase().as_str() {
        "IMAGE" | "INSTANCE" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            let sop_uid    = extract_uid(obj, SOP_UID_TAG)?;
            Some(InstanceId::Instance { study_uid, series_uid, sop_uid })
        }
        "SERIES" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            Some(InstanceId::Series { study_uid, series_uid })
        }
        _ => Some(InstanceId::Study { study_uid }),
    }
}

fn extract_uid(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse study / series UIDs from raw dataset bytes (best-effort; empty strings on error).
fn extract_study_series(bytes: &[u8], ts_uid: &str) -> (String, String) {
    let ts = TransferSyntaxRegistry
        .get(ts_uid)
        .or_else(|| TransferSyntaxRegistry.get(EXPLICIT_VR_LE));
    let Some(ts) = ts else { return (String::new(), String::new()) };
    let Ok(obj) = InMemDicomObject::read_dataset_with_ts(Cursor::new(bytes), ts) else {
        return (String::new(), String::new());
    };
    (
        extract_uid(&obj, STUDY_UID_TAG).unwrap_or_default(),
        extract_uid(&obj, SERIES_UID_TAG).unwrap_or_default(),
    )
}

/// Re-encode `bytes` from `from_ts` to `to_ts`.
fn transcode_dataset(bytes: &[u8], from_ts: &str, to_ts: &str) -> anyhow::Result<Vec<u8>> {
    let ts_in  = TransferSyntaxRegistry.get(from_ts)
        .ok_or_else(|| anyhow!("unknown source transfer syntax: {}", from_ts))?;
    let obj    = InMemDicomObject::read_dataset_with_ts(Cursor::new(bytes), ts_in)?;
    let ts_out = TransferSyntaxRegistry.get(to_ts)
        .ok_or_else(|| anyhow!("unknown target transfer syntax: {}", to_ts))?;
    let mut out = Vec::new();
    obj.write_dataset_with_ts(&mut out, ts_out)?;
    Ok(out)
}
