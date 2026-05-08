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
//! Shared PDU I/O helpers and codec utilities for the SCP handler.

use std::io::{Read, Write};

use anyhow::{anyhow, Result};
use dicom_core::{header::Header, DataElement, PrimitiveValue, Tag, VR};
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::{
    association::{server::ServerAssociation, CloseSocket, SyncAssociation},
    pdu::{Pdu, PDataValue, PDataValueType},
};
use tracing::{debug, warn};

use crate::dimse::{
    DimseCommand, C_ECHO_RQ, C_FIND_RQ, C_GET_RQ, C_MOVE_RQ, C_STORE_RQ, EXPLICIT_VR_LE,
    IMPLICIT_VR_LE, RT_SOP_CLASSES,
};

// ── Association message type ──────────────────────────────────────────────────

pub(super) enum AssocMessage {
    CFind  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CGet   { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CMove  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CStore { cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CEcho  { cmd: DimseCommand, ctx_id: u8 },
    Release,
    Abort,
    Unknown(u16),
}

// ── Message receiving ─────────────────────────────────────────────────────────

pub(super) fn receive_message<S>(assoc: &mut ServerAssociation<S>) -> Result<AssocMessage>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut data_bytes: Vec<u8> = Vec::new();
    let mut ctx_id: u8 = 0;
    let mut cmd_complete = false;
    let mut data_complete = false;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            if !cmd.has_dataset() || data_complete {
                if cmd.command_field == C_ECHO_RQ {
                    return Ok(AssocMessage::CEcho { cmd, ctx_id });
                }
                let ts_uid = resolve_ts(assoc, ctx_id);
                return Ok(dispatch(cmd, data_bytes, ctx_id, ts_uid));
            }
        }

        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error: {}", e))?;

        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    log_pdv(&pdv);
                    match pdv.value_type {
                        PDataValueType::Command => {
                            ctx_id = pdv.presentation_context_id;
                            cmd_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { cmd_complete = true; }
                        }
                        PDataValueType::Data => {
                            data_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { data_complete = true; }
                        }
                    }
                }
            }
            Pdu::ReleaseRQ => return Ok(AssocMessage::Release),
            Pdu::AbortRQ { .. } => return Ok(AssocMessage::Abort),
            other => {
                debug!("Ignoring unexpected PDU during message receive: {:?}", other);
            }
        }
    }
}

fn dispatch(cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String) -> AssocMessage {
    match cmd.command_field {
        C_FIND_RQ  => AssocMessage::CFind  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_GET_RQ   => AssocMessage::CGet   { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_MOVE_RQ  => AssocMessage::CMove  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_STORE_RQ => AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid },
        other      => AssocMessage::Unknown(other),
    }
}

fn resolve_ts<S: Read + Write + CloseSocket>(assoc: &ServerAssociation<S>, ctx_id: u8) -> String {
    assoc.presentation_contexts().iter()
        .find(|pc| pc.id == ctx_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| EXPLICIT_VR_LE.to_string())
}

fn log_pdv(pdv: &PDataValue) {
    debug!(ctx_id = pdv.presentation_context_id, value_type = ?pdv.value_type,
           is_last = pdv.is_last, bytes = pdv.data.len(), "P-DATA PDV");
}

// ── Presentation context lookup ───────────────────────────────────────────────

pub(super) fn find_presentation_context<S: Read + Write + CloseSocket>(
    assoc: &ServerAssociation<S>,
    sop_class_uid: &str,
) -> Option<(u8, String)> {
    use dicom_ul::pdu::PresentationContextResultReason;

    let accepted: Vec<_> = assoc
        .presentation_contexts()
        .iter()
        .filter(|pc| {
            pc.abstract_syntax == sop_class_uid
                && pc.reason == PresentationContextResultReason::Acceptance
        })
        .collect();

    // For RT SOP classes prefer Implicit VR LE to avoid transcoding issues with
    // attributes whose values exceed the Explicit VR 16-bit length limit (e.g. DVH Data).
    if RT_SOP_CLASSES.contains(&sop_class_uid) {
        if let Some(pc) = accepted.iter().find(|pc| pc.transfer_syntax == IMPLICIT_VR_LE) {
            return Some((pc.id, pc.transfer_syntax.clone()));
        }
    }

    accepted.first().map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

// ── C-STORE-RSP receiver (used by C-GET sub-ops) ─────────────────────────────

pub(super) fn receive_cstore_rsp<S>(assoc: &mut ServerAssociation<S>) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut cmd_complete = false;
    loop {
        if cmd_complete {
            return Ok(DimseCommand::parse(&cmd_bytes)?.status);
        }
        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error waiting for C-STORE-RSP: {}", e))?;
        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Command {
                        cmd_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last { cmd_complete = true; }
                    }
                }
            }
            other => return Err(anyhow!("Unexpected PDU waiting for C-STORE-RSP: {:?}", other)),
        }
    }
}

// ── PDV senders ───────────────────────────────────────────────────────────────

pub(super) fn send_command<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    data: Vec<u8>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Command,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send command PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent command PDV");
    Ok(())
}

pub(super) fn send_data<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    data: Vec<u8>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Data,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send data PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent data PDV");
    Ok(())
}

pub(super) fn send_data_chunked<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    data: Vec<u8>,
    max_pdu_length: usize,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let chunk_size = max_pdu_length.saturating_sub(6).max(512);
    let total = data.len();
    if total == 0 {
        return send_data(assoc, ctx_id, vec![]);
    }
    let mut offset = 0usize;
    while offset < total {
        let end = (offset + chunk_size).min(total);
        let is_last = end == total;
        let chunk = data[offset..end].to_vec();
        offset = end;
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: ctx_id, value_type: PDataValueType::Data,
            is_last, data: chunk,
        }] }).map_err(|e| anyhow!("Failed to send data PDV chunk: {}", e))?;
    }
    debug!(ctx_id, total_bytes = total, "Sent chunked data PDVs");
    Ok(())
}

// ── Dataset codec ─────────────────────────────────────────────────────────────

pub(super) fn decode_dataset(data: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
    let cursor = std::io::Cursor::new(data);
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => InMemDicomObject::read_dataset_with_ts(cursor, ts)
            .map_err(|e| anyhow!("Failed to decode dataset (TS={}): {}", ts_uid, e)),
        None => {
            warn!(ts_uid, "Unknown TS; falling back to Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            InMemDicomObject::read_dataset_with_ts(cursor, fallback)
                .map_err(|e| anyhow!("Failed to decode dataset (fallback TS): {}", e))
        }
    }
}

pub(super) fn encode_dataset(obj: &InMemDicomObject, ts_uid: &str) -> Result<Vec<u8>> {
    // Implicit VR LE uses 4-byte length fields for all elements, so any value length is
    // representable. Explicit VR transfer syntaxes use a 2-byte length field for a subset
    // of VRs (max 65534 bytes). dicom-encoding silently truncates lengths that exceed u16,
    // producing corrupt headers. Per PS3.5 §6.2.2 we promote those elements to VR=UN,
    // which always uses a 4-byte length field.
    let mut cloned;
    let obj = if ts_uid != IMPLICIT_VR_LE {
        cloned = obj.clone();
        promote_oversized_to_un(&mut cloned);
        &cloned
    } else {
        obj
    };

    let mut buf = Vec::new();
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => obj.write_dataset_with_ts(&mut buf, ts)
            .map_err(|e| anyhow!("Failed to encode dataset (TS={}): {}", ts_uid, e))?,
        None => {
            warn!(ts_uid, "Unknown TS; encoding with Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            obj.write_dataset_with_ts(&mut buf, fallback)
                .map_err(|e| anyhow!("Failed to encode dataset (fallback TS): {}", e))?;
        }
    }
    Ok(buf)
}

/// Walk `obj` (and all nested sequence items recursively) and replace any short-VR element
/// whose serialised byte length exceeds 65534 with a VR=UN element carrying the same raw
/// bytes.  Must be called on a clone — it mutates in place.
///
/// Short-VR types (AE AS AT CS DA DS DT FL FD IS LO LT PN SH SL SS ST TM UI UL US) use a
/// 2-byte length field in Explicit VR transfer syntaxes. VR=UN always uses a 4-byte field.
fn promote_oversized_to_un(obj: &mut InMemDicomObject) {
    const LIMIT: usize = 65534;

    // ── 1. Fix oversized primitives at this level ─────────────────────────────
    let to_replace: Vec<(Tag, Vec<u8>)> = obj
        .iter()
        .filter(|e| uses_short_length_in_explicit_vr(e.vr()))
        .filter_map(|e| {
            e.to_bytes()
                .ok()
                .filter(|b| b.len() > LIMIT)
                .map(|b| (e.tag(), b.into_owned()))
        })
        .collect();

    for (tag, bytes) in to_replace {
        warn!(tag = ?tag, len = bytes.len(), "Promoting oversized element to VR=UN for Explicit VR encoding (PS3.5 §6.2.2)");
        obj.put(DataElement::new(tag, VR::UN, PrimitiveValue::from(bytes)));
    }

    // ── 2. Recurse into sequence items ────────────────────────────────────────
    let sq_tags: Vec<Tag> = obj
        .iter()
        .filter(|e| e.vr() == VR::SQ)
        .map(|e| e.tag())
        .collect();

    for sq_tag in sq_tags {
        obj.update_value(sq_tag, |v| {
            if let Some(items) = v.items_mut() {
                for item in items.iter_mut() {
                    promote_oversized_to_un(item);
                }
            }
        });
    }
}

fn uses_short_length_in_explicit_vr(vr: VR) -> bool {
    matches!(
        vr,
        VR::AE | VR::AS | VR::AT | VR::CS | VR::DA | VR::DS | VR::DT
            | VR::FL | VR::FD | VR::IS | VR::LO | VR::LT | VR::PN | VR::SH
            | VR::SL | VR::SS | VR::ST | VR::TM | VR::UI | VR::UL | VR::US
    )
}

/// Extract Study and Series Instance UIDs from raw dataset bytes.
/// Returns empty strings on failure — used for non-blocking transfer recording only.
pub(super) fn extract_transfer_uids(data: &[u8], ts: &str) -> (String, String) {
    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);
    match decode_dataset(data, ts) {
        Ok(obj) => {
            let st = obj.element_opt(STUDY_UID)
                .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
                .unwrap_or_default();
            let se = obj.element_opt(SERIES_UID)
                .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
                .unwrap_or_default();
            (st, se)
        }
        Err(_) => (String::new(), String::new()),
    }
}
