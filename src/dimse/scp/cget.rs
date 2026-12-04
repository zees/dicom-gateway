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
//! C-GET-RQ handler and C-STORE sub-operation helper.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_ul::association::{server::ServerAssociation, CloseSocket, SyncAssociation};
use dicom_ul::pdu::PresentationContextResultReason;
use tracing::{debug, error, info};

use crate::audit::context::TransferAudit;
use crate::backend::{Backend, BackendTrait, InstanceData, InstanceId, RetrieveOptions};
use crate::dimse::{
    build_cget_rsp_command, build_cget_rsp_command_with, build_cstore_rq_command, DimseCommand,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS,
    STATUS_WARNING_SUBOP_INCOMPLETE, VERIFICATION_SOP_CLASS,
};
use crate::perf::OpMeter;
use crate::tui::GatewayState;
use crate::tui::state::{TransferEntry, TransferProtocol};

use super::mapping::{cget_uids, query_level, split_uid_list};
use dicom_object::InMemDicomObject;
use super::pdu::{
    audit_ids, decode_dataset, encode_dataset, extract_transfer_uids, transcode_dataset,
    find_presentation_context, receive_cstore_rsp,
    send_command, send_data,
};

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_cget<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    gateway: &Arc<GatewayState>,
    dest_aet: &str,
    dest_addr: &str,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-GET-RQ");

    // A list of UIDs is one scope per UID, retrieved one after another into
    // the same sub-operation counts.
    let ids = split_uid_list(&identifier, &level)
        .iter()
        .map(|one| cget_scope(one, &level))
        .collect::<Result<Vec<_>>>()?;
    meter.scope_id(&match ids.as_slice() {
        [InstanceId::Instance { study_uid, series_uid, .. }, _, ..] =>
            InstanceId::Series { study_uid: study_uid.clone(), series_uid: series_uid.clone() },
        [InstanceId::Series { study_uid, .. }, _, ..] => InstanceId::Study { study_uid: study_uid.clone() },
        [first, ..] => first.clone(),
        [] => unreachable!("split_uid_list returns at least the identifier"),
    });
    // What the requester can receive is what its association accepted; a
    // DIMSE backend proposes exactly that to the PACS.
    let options = RetrieveOptions { storage_classes: Some(requester_storage_classes(assoc)), ..Default::default() };

    let mut completed: u16 = 0;
    let mut failed: u16 = 0;
    let mut warnings: u16 = 0;
    let mut next_msg_id: u16 = cmd.message_id.wrapping_add(1);
    // For the final response: the instances that failed, where known, and
    // why the first failure happened, so the requester can say more than
    // "Unable to process".
    let mut failed_uids: Vec<String> = Vec::new();
    let mut reason: Option<String> = None;

    for id in &ids {
        let mut rx = meter.backend(backend.retrieve(id, token, &options)).await
            .map_err(|e| anyhow!("C-GET backend retrieve error: {e}"))?;

        while let Some(result) = meter.backend(rx.recv()).await {
            let instance = match result {
                Ok(i) => i,
                Err(e) => {
                    error!(error = %e, "C-GET retrieve error");
                    reason.get_or_insert_with(|| format!("Retrieve failed: {e}"));
                    failed = failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    continue;
                }
            };
            let InstanceData { sop_class_uid, sop_instance_uid, transfer_syntax, payload } = instance;
            // Retrieved from the backend either way; delivered or not decides
            // the requester's leg.
            let ids = audit.as_ref().map(|_| match &payload {
                crate::backend::Payload::Memory(bytes) => audit_ids(bytes, &transfer_syntax),
                crate::backend::Payload::File(_) => tokio::task::block_in_place(|| {
                    payload
                        .head(super::pdu::TRANSFER_UID_PROBE)
                        .map(|head| audit_ids(&head, &transfer_syntax))
                        .unwrap_or_default()
                }),
            });
            let record = |delivered: bool| {
                if let (Some(audit), Some(ids)) = (&audit, &ids) {
                    audit.add(ids, &sop_class_uid, Some(delivered), Some(true));
                }
            };
            if find_presentation_context(assoc, &sop_class_uid).is_none() {
                record(false);
                // Proposed and refused at negotiation is the gateway's doing,
                // already recorded as refused; never proposed is the requester's.
                match refused_context(assoc, &sop_class_uid) {
                    Some(why) => {
                        error!(sop_class = %sop_class_uid, sop_instance = %sop_instance_uid, reason = ?why,
                               "No presentation context for SOP class {}; the requester proposed it, \
                                but the gateway refused the context", sop_class_uid);
                        reason.get_or_insert_with(|| format!("Context refused by gateway: {sop_class_uid}"));
                    }
                    None => {
                        error!(sop_class = %sop_class_uid, sop_instance = %sop_instance_uid,
                               "No presentation context for SOP class {}; the requester did not propose it", sop_class_uid);
                        gateway.sop_classes.record_not_offered(dest_aet, &sop_class_uid);
                        reason.get_or_insert_with(|| format!("Not proposed by requester: {sop_class_uid}"));
                    }
                }
                failed_uids.push(sop_instance_uid);
                failed = failed.saturating_add(1);
                let rsp = build_cget_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
                    0, completed, failed, warnings,
                );
                tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp)))?;
                continue;
            }
            let (study_uid, series_uid) = match &payload {
                crate::backend::Payload::Memory(bytes) => extract_transfer_uids(bytes, &transfer_syntax),
                // Peeking at a file-backed dataset reads from disk.
                crate::backend::Payload::File(_) => tokio::task::block_in_place(|| {
                    payload
                        .head(super::pdu::TRANSFER_UID_PROBE)
                        .map(|head| extract_transfer_uids(&head, &transfer_syntax))
                        .unwrap_or_default()
                }),
            };
            let size = payload.len();
            match tokio::task::block_in_place(|| {
                do_cstore_subop_raw(
                    assoc,
                    &sop_class_uid,
                    &sop_instance_uid,
                    payload,
                    &transfer_syntax,
                    &mut next_msg_id,
                    meter,
                )
            }) {
                Ok(status) => {
                    update_counters(status, &mut completed, &mut failed, &mut warnings);
                    record(status == 0x0000 || status & 0xF000 == 0xB000);
                    if status != 0x0000 && status & 0xF000 != 0xB000 {
                        reason.get_or_insert_with(|| format!("Requester answered C-STORE with 0x{status:04X}"));
                        failed_uids.push(sop_instance_uid.clone());
                    }
                    if status == 0x0000 || status & 0xF000 == 0xB000 {
                        meter.instance(&sop_class_uid, &sop_instance_uid);
                        meter.bytes(size);
                        meter.first();
                        gateway.push_outgoing(TransferEntry {
                            seq: 0, // numbered on push
                            sop_instance_uid,
                            sop_class_uid,
                            study_instance_uid: study_uid,
                            series_instance_uid: series_uid,
                            peer_aet: dest_aet.to_string(),
                            peer_addr: dest_addr.to_string(),
                            incoming: false,
                            protocol: TransferProtocol::Dimse,
                            time: std::time::SystemTime::now(),
                        });
                    }
                }
                Err(e) => {
                    error!(error = %e, "C-STORE sub-op failed");
                    record(false);
                    reason.get_or_insert_with(|| format!("C-STORE sub-operation failed: {e}"));
                    failed_uids.push(sop_instance_uid);
                    failed += 1;
                }
            }

            let rsp = build_cget_rsp_command(
                &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
                0, completed, failed, warnings,
            );
            tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp)))?;
        }
    }

    let final_status = if failed == 0 && warnings == 0 {
        STATUS_SUCCESS
    } else if completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(msg_id = cmd.message_id, completed, failed, warnings, "Sending C-GET-RSP final");
    // PS3.4 C.4.3.1.4: a failure carries an Error Comment; any response with
    // failed sub-operations, an identifier with the Failed SOP Instance UID
    // List. A retrieve error that named no instance adds none to it.
    let comment = (final_status == STATUS_FAILURE_CANNOT_UNDERSTAND).then_some(reason).flatten();
    let identifier = if failed_uids.is_empty() {
        None
    } else {
        Some(tokio::task::block_in_place(|| failed_instance_identifier(&failed_uids, ts_uid))?)
    };
    let rsp = build_cget_rsp_command_with(
        &cmd.affected_sop_class, cmd.message_id, final_status,
        [0, completed, failed, warnings], identifier.is_some(), comment.as_deref(),
    );
    if let Some(audit) = &audit {
        audit.complete();
    }
    tokio::task::block_in_place(|| meter.delivery(|| -> Result<()> {
        send_command(assoc, ctx_id, rsp)?;
        match identifier {
            Some(identifier) => send_data(assoc, ctx_id, identifier),
            None => Ok(()),
        }
    }))?;
    Ok(final_status)
}

/// The final response's identifier: Failed SOP Instance UID List (0008,0058),
/// in the transfer syntax of the C-GET's own context.
fn failed_instance_identifier(uids: &[String], ts_uid: &str) -> Result<Vec<u8>> {
    use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(
        Tag(0x0008, 0x0058),
        VR::UI,
        PrimitiveValue::Strs(uids.iter().cloned().collect()),
    ));
    encode_dataset(&obj, ts_uid)
}

/// The retrieve scope one C-GET identifier names at `level`.
fn cget_scope(identifier: &InMemDicomObject, level: &str) -> Result<InstanceId> {
    let (study_uid, series_uid, sop_uid) = cget_uids(identifier);
    let study_uid = study_uid.ok_or_else(|| anyhow!("C-GET-RQ missing StudyInstanceUID"))?;
    Ok(match level {
        "SERIES" => InstanceId::Series {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-GET SERIES missing SeriesInstanceUID"))?,
        },
        "IMAGE" => InstanceId::Instance {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SeriesInstanceUID"))?,
            sop_uid: sop_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SOPInstanceUID"))?,
        },
        other => {
            if other != "STUDY" && other != "PATIENT" {
                tracing::warn!(level = other, "Unknown QR level for C-GET; defaulting to STUDY");
            }
            InstanceId::Study { study_uid }
        }
    })
}

/// Why the gateway refused the requester's context for `sop_class_uid`, or
/// `None` if the requester never proposed one.
fn refused_context<S>(assoc: &ServerAssociation<S>, sop_class_uid: &str) -> Option<PresentationContextResultReason>
where
    S: Read + Write + CloseSocket,
{
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax.trim_end_matches('\0').trim() == sop_class_uid)
        .map(|pc| pc.reason.clone())
}

/// Storage classes the requester accepted contexts for: everything accepted
/// but Verification and the query/retrieve and worklist models.
fn requester_storage_classes<S>(assoc: &ServerAssociation<S>) -> Vec<String>
where
    S: Read + Write + CloseSocket,
{
    let mut classes: Vec<String> = Vec::new();
    for pc in assoc.presentation_contexts() {
        let uid = pc.abstract_syntax.trim_end_matches('\0').trim();
        let service = uid == VERIFICATION_SOP_CLASS
            || uid.starts_with("1.2.840.10008.5.1.4.1.2.")
            || uid.starts_with("1.2.840.10008.5.1.4.31");
        if pc.reason == PresentationContextResultReason::Acceptance
            && !service
            && !classes.iter().any(|c| c == uid)
        {
            classes.push(uid.to_string());
        }
    }
    classes
}

/// Send one C-STORE sub-op, transcoding only if the stored transfer syntax
/// differs from the negotiated one. A file-backed payload that needs no
/// transcoding is read from its file as its PDVs are sent.
/// Must be called inside block_in_place.
fn do_cstore_subop_raw<S>(
    assoc: &mut ServerAssociation<S>,
    sop_class_uid: &str,
    sop_instance_uid: &str,
    raw: crate::backend::Payload,
    stored_ts: &str,
    next_msg_id: &mut u16,
    meter: &OpMeter,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let (store_ctx_id, negotiated_ts) = find_presentation_context(assoc, sop_class_uid)
        .ok_or_else(|| anyhow!("No presentation context for SOP class {}", sop_class_uid))?;

    let dataset = if stored_ts == negotiated_ts {
        raw
    } else {
        crate::backend::Payload::from(transcode_dataset(raw.bytes()?, stored_ts, &negotiated_ts)?)
    };

    let msg_id = *next_msg_id;
    *next_msg_id = next_msg_id.wrapping_add(1);

    let store_cmd = build_cstore_rq_command(sop_class_uid, msg_id, sop_instance_uid);
    let send_max_pdu = assoc.requestor_max_pdu_length();

    debug!(sop_instance = %sop_instance_uid, ctx_id = store_ctx_id,
           ts = %negotiated_ts, bytes = dataset.len(), "Sending C-STORE-RQ");

    // Transcoding above is the gateway's own work; only the exchange with the
    // requester counts as delivery — including reads of a file-backed dataset,
    // which happen as it is sent.
    let status = meter.delivery(|| -> Result<u16> {
        send_command(assoc, store_ctx_id, store_cmd)?;
        super::pdu::send_payload_chunked(assoc, store_ctx_id, &dataset, send_max_pdu as usize)?;
        receive_cstore_rsp(assoc)
    })?;
    debug!(status, "C-STORE-RSP received");
    Ok(status)
}

fn update_counters(status: u16, completed: &mut u16, failed: &mut u16, warnings: &mut u16) {
    if status == 0x0000 {
        *completed += 1;
    } else if status & 0xF000 == 0xB000 {
        *completed += 1;
        *warnings += 1;
    } else {
        *failed += 1;
    }
}
