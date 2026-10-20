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
//! C-GET SCU implementation (DIMSE PS3.4 §C.4.3).
//!
//! The PACS responds to a C-GET-RQ by sending C-STORE-RQ sub-operations back
//! on the **same** association.  This module handles that loop: for each
//! incoming C-STORE-RQ we collect the dataset, acknowledge it with a
//! C-STORE-RSP, and accumulate the result.  The loop ends when the PACS
//! sends a final C-GET-RSP with status 0x0000.
//!
//! **This module is fully synchronous** — callers must run it inside
//! `tokio::task::spawn_blocking`.

use std::io::{Read, Write};

use dicom_ul::{
    association::CloseSocket,
    pdu::{PDataValue, PDataValueType, Pdu},
    ClientAssociation,
};
use tracing::{debug, warn};

use super::{
    client::STUDY_ROOT_GET,
    encode::{
        build_c_get_rq, build_c_store_rsp, identifier_for_context, parse_c_store_rq_command,
        parse_command_field, parse_command_response, parse_failed_suboperations,
    },
};
use crate::error::{GatewayError, Result};

// ─── Result type ─────────────────────────────────────────────────────────────

/// A single DICOM instance received as a C-STORE sub-operation during C-GET.
pub struct CGetResult {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    /// UID of the transfer syntax the PACS used for this instance.
    pub transfer_syntax_uid: String,
    /// Raw dataset bytes in `transfer_syntax_uid` encoding (no Part 10 preamble).
    pub dataset_bytes: Vec<u8>,
}

/// How a C-GET ended, as the PACS's final C-GET-RSP reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CGetOutcome {
    /// Final status: `0x0000`, `0xB000`, `0xFE00`, or a failure.
    pub status: u16,
    /// Number of Failed Sub-operations (0000,1022), read whatever the status.
    pub failed: u16,
    /// Instances received on this C-GET.
    pub received: usize,
}

impl CGetOutcome {
    /// Success, warning or cancel — the PACS did what it could.
    pub fn completed(&self) -> bool {
        matches!(self.status, 0x0000 | 0xFE00) || self.status & 0xF000 == 0xB000
    }
}

// ─── PC lookup ───────────────────────────────────────────────────────────────

/// Find the negotiated presentation-context ID for Study Root C-GET.
pub fn find_study_root_get_pc<S: Read + Write + CloseSocket>(assoc: &ClientAssociation<S>) -> Result<u8> {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == STUDY_ROOT_GET)
        .map(|pc| pc.id)
        .ok_or(GatewayError::NoPresentationContext(STUDY_ROOT_GET))
}

// ─── PDU helpers ─────────────────────────────────────────────────────────────

/// Collects P-DATA PDV fragments of the requested `want` type until `is_last`.
///
/// PDV items of a different type that arrive in the same P-DATA-TF PDU are
/// stored in `spillover` so the next call can consume them without losing data.
/// This handles PACS implementations that pack Command + Data PDVs in a single
/// P-DATA-TF (valid per DICOM PS3.8 §9.3.5).
#[allow(unused_assignments)]
pub(super) fn collect_pdata<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    want: PDataValueType,
    spillover: &mut Vec<PDataValue>,
) -> Result<(u8, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut pc_id = 0u8;

    // First drain any matching items left over from a previous call
    let prev = std::mem::take(spillover);
    let mut leftover = Vec::new();
    for item in prev {
        if item.value_type == want {
            pc_id = item.presentation_context_id;
            buf.extend_from_slice(&item.data);
            if item.is_last {
                spillover.extend(leftover);
                return Ok((pc_id, buf));
            }
        } else {
            leftover.push(item);
        }
    }
    spillover.extend(leftover);

    loop {
        let received = crate::perf::dimse::receiving(|| assoc.receive());
        match received.map_err(GatewayError::dimse)? {
            Pdu::PData { data } => {
                let mut done = false;
                for item in data {
                    if !done && item.value_type == want {
                        pc_id = item.presentation_context_id;
                        buf.extend_from_slice(&item.data);
                        if item.is_last {
                            done = true;
                            // Don't return yet — drain remaining items to spillover
                        }
                    } else {
                        spillover.push(item);
                    }
                }
                if done {
                    return Ok((pc_id, buf));
                }
            }
            other => {
                warn!(pdu = ?other, "Unexpected PDU while collecting P-DATA");
                return Err(GatewayError::UnexpectedPdu);
            }
        }
    }
}

fn send<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>, pdu: Pdu) -> Result<()> {
    assoc.send(&pdu).map_err(GatewayError::dimse)
}

/// What one PDV item adds to its value inside a P-DATA-TF: the item length
/// (4 bytes), the presentation context ID and the message control header.
const PDV_ITEM_OVERHEAD: usize = 6;

/// Send a request's command and identifier as two PDVs of one P-DATA-TF, so
/// the request costs one write and one packet. When the two together exceed
/// the acceptor's maximum PDU length — only a very large identifier, such as
/// a long UID list — the identifier follows in PDUs of its own, fragmented
/// to fit.
pub(super) fn send_request<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    command: Vec<u8>,
    identifier: Vec<u8>,
) -> Result<()> {
    let pdv = |value_type, data| PDataValue { presentation_context_id: pc_id, value_type, is_last: true, data };
    let packed = command.len() + identifier.len() + 2 * PDV_ITEM_OVERHEAD;
    debug!(pc_id, command = command.len(), identifier = identifier.len(), "Sending request");
    if packed <= assoc.acceptor_max_pdu_length() as usize {
        send(assoc, Pdu::PData {
            data: vec![pdv(PDataValueType::Command, command), pdv(PDataValueType::Data, identifier)],
        })
    } else {
        send(assoc, Pdu::PData { data: vec![pdv(PDataValueType::Command, command)] })?;
        let mut pdata = assoc.send_pdata(pc_id);
        pdata.write_all(&identifier)?;
        pdata.finish()?;
        Ok(())
    }
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// Execute a Study Root C-GET and return all received DICOM instances.
///
/// Convenience wrapper over [`execute_cget_with`] that collects into a `Vec`.
/// Production code streams via the visitor variant; tests use this.
#[cfg(test)]
pub fn execute_cget<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<CGetResult>> {
    let mut results = Vec::new();
    let outcome = execute_cget_with(assoc, pc_id, message_id, identifier_bytes, &mut |r| {
        results.push(r);
        true
    })?;
    if !outcome.completed() {
        return Err(GatewayError::DimseStatus(outcome.status));
    }
    Ok(results)
}

/// Execute a Study Root C-GET, invoking `on_instance` for each instance as
/// its C-STORE sub-operation completes — before the sub-operation is
/// acknowledged, so a slow consumer throttles the PACS via DIMSE flow
/// control. Return `false` from the callback to abandon the transfer (the
/// consumer is gone); the function then errors out and the caller drops the
/// association.
///
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset containing
/// QueryRetrieveLevel and the relevant UID(s).
///
/// Returns the final status and the number of sub-operations the PACS reports
/// as failed — instances that were never sent. A failure status is returned,
/// not raised: when every sub-operation fails the PACS answers with one, and
/// the failed count is what the caller needs to recover. Only a broken
/// exchange is an error.
pub fn execute_cget_with<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
    on_instance: &mut dyn FnMut(CGetResult) -> bool,
) -> Result<CGetOutcome> {
    let identifier_bytes = identifier_for_context(assoc, pc_id, identifier_bytes)?;
    debug!(message_id, "C-GET-RQ");
    send_request(assoc, pc_id, build_c_get_rq(STUDY_ROOT_GET, message_id), identifier_bytes)?;
    crate::perf::dimse::requested();

    let mut count = 0usize;
    let failed: u16;
    let status: u16;
    let mut spillover: Vec<PDataValue> = Vec::new();

    loop {
        let (recv_pc_id, cmd_bytes) = collect_pdata(assoc, PDataValueType::Command, &mut spillover)?;
        let cmd_field = parse_command_field(&cmd_bytes)
            .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
        debug!(cmd_field = format!("0x{cmd_field:04X}"), recv_pc_id, "Received command in C-GET loop");

        match cmd_field {
            // C-STORE-RQ — PACS is pushing an instance back to us
            0x0001 => {
                let (sop_class, sop_instance, store_msg_id, _) =
                    parse_c_store_rq_command(&cmd_bytes)
                        .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
                debug!(sop_instance = %sop_instance, "Receiving C-STORE-RQ sub-operation");

                let (data_pc_id, dataset_bytes) =
                    collect_pdata(assoc, PDataValueType::Data, &mut spillover)?;
                crate::perf::dimse::received(dataset_bytes.len());

                let ts_uid = assoc
                    .presentation_contexts()
                    .iter()
                    .find(|pc| pc.id == data_pc_id)
                    .map(|pc| pc.transfer_syntax.clone())
                    .unwrap_or_else(|| "1.2.840.10008.1.2".to_string());
                debug!(ts_uid, sop_instance = %sop_instance, "Received dataset");

                count += 1;
                if !on_instance(CGetResult {
                    sop_class_uid: sop_class.clone(),
                    sop_instance_uid: sop_instance.clone(),
                    transfer_syntax_uid: ts_uid,
                    dataset_bytes,
                }) {
                    return Err(GatewayError::Dimse(
                        "C-GET consumer dropped; abandoning transfer".to_string(),
                    ));
                }

                let rsp = build_c_store_rsp(&sop_class, &sop_instance, store_msg_id, 0x0000);
                send(assoc, Pdu::PData {
                    data: vec![PDataValue {
                        presentation_context_id: recv_pc_id,
                        value_type: PDataValueType::Command,
                        is_last: true,
                        data: rsp,
                    }],
                })?;
                debug!(sop_instance = %sop_instance, "Sent C-STORE-RSP");
            }

            // C-GET-RSP
            0x8010 => {
                let (rsp_status, has_dataset) = parse_command_response(&cmd_bytes)
                    .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
                debug!(status = format!("0x{rsp_status:04X}"), has_dataset, "C-GET-RSP");
                if has_dataset {
                    // Left unread, the identifier would be taken for the next
                    // command — or linger unread before the release.
                    let (_, identifier) = collect_pdata(assoc, PDataValueType::Data, &mut spillover)?;
                    log_failed_instance_list(assoc, pc_id, &identifier);
                }
                if matches!(rsp_status, 0xFF00 | 0xFF01) {
                    continue;
                }
                status = rsp_status;
                failed = parse_failed_suboperations(&cmd_bytes)
                    .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
                match status {
                    0x0000 => {}
                    0xB000 => warn!(failed, "C-GET completed with warnings (0xB000)"),
                    _ => warn!(status = format!("0x{status:04X}"), failed, "C-GET non-success status"),
                }
                break;
            }

            other => {
                warn!(cmd_field = format!("0x{other:04X}"), "Unexpected command field in C-GET loop");
                return Err(GatewayError::UnexpectedPdu);
            }
        }
    }

    debug!(count, failed, "C-GET complete");
    Ok(CGetOutcome { status, failed, received: count })
}

/// Log the Failed SOP Instance UID List (0008,0058) a C-GET-RSP identifier
/// may carry. It names no SOP class, so it is of no use beyond the log.
fn log_failed_instance_list<S: Read + Write + CloseSocket>(
    assoc: &ClientAssociation<S>,
    pc_id: u8,
    identifier: &[u8],
) {
    let ts = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == pc_id)
        .map(|pc| pc.transfer_syntax.as_str())
        .unwrap_or("1.2.840.10008.1.2");
    let uids = crate::dimse::scp::pdu::decode_dataset(identifier, ts).ok().and_then(|obj| {
        obj.element_opt(dicom_core::Tag(0x0008, 0x0058))
            .ok()
            .flatten()
            .and_then(|e| e.to_str().ok().map(|s| s.trim_end_matches('\0').to_string()))
    });
    match uids {
        Some(list) => debug!(failed_sop_instances = %list, "C-GET-RSP names failed instances"),
        None => debug!(len = identifier.len(), "C-GET-RSP carries an identifier"),
    }
}
