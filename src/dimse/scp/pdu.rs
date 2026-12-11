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
//! Shared PDU I/O helpers and codec utilities for the SCP handler.

use std::{io::{Read, Write}, time::Instant};

use anyhow::{anyhow, Context, Result};
use bytes::Bytes;
use dicom_core::{header::Header, DataElement, PrimitiveValue, Tag, VR};
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::{
    association::{server::ServerAssociation, CloseSocket, SyncAssociation},
    pdu::{Pdu, PDataValue, PDataValueType},
};
use tracing::{debug, warn};

use crate::codec::rle;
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

/// Receive one complete DIMSE message.
///
/// Also returns when its first P-DATA PDU arrived: the operation starts there,
/// so receiving a large C-STORE dataset is part of its measured time.
pub(super) fn receive_message<S>(assoc: &mut ServerAssociation<S>) -> Result<(AssocMessage, Instant)>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut data_bytes: Vec<u8> = Vec::new();
    let mut ctx_id: u8 = 0;
    let mut cmd_complete = false;
    let mut data_complete = false;
    let mut first_pdu: Option<Instant> = None;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            if !cmd.has_dataset() || data_complete {
                let started = first_pdu.unwrap_or_else(Instant::now);
                if cmd.command_field == C_ECHO_RQ {
                    return Ok((AssocMessage::CEcho { cmd, ctx_id }, started));
                }
                let ts_uid = resolve_ts(assoc, ctx_id);
                return Ok((dispatch(cmd, data_bytes, ctx_id, ts_uid), started));
            }
        }

        let pdu = assoc.receive()
            // `context` rather than a formatted `anyhow!`: the association loop
            // inspects the source chain to tell an idle timeout from a real fault.
            .context("PDU receive error")?;

        match pdu {
            Pdu::PData { data } => {
                first_pdu.get_or_insert_with(Instant::now);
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
            Pdu::ReleaseRQ => return Ok((AssocMessage::Release, Instant::now())),
            Pdu::AbortRQ { .. } => return Ok((AssocMessage::Abort, Instant::now())),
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
    if RT_SOP_CLASSES.contains(&sop_class_uid)
        && let Some(pc) = accepted.iter().find(|pc| pc.transfer_syntax == IMPLICIT_VR_LE)
    {
        return Some((pc.id, pc.transfer_syntax.clone()));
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
    data: bytes::Bytes,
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

/// Leading bytes of a file-backed dataset read to find its Study and Series
/// Instance UIDs; both sit near the start of a dataset.
pub(crate) const TRANSFER_UID_PROBE: usize = 1 << 20;

/// [`send_data_chunked`] for a payload that may still be in its file. The file
/// is read a block at a time and cut into PDVs as they go out, so a
/// file-backed instance never sits in memory whole.
pub(super) fn send_payload_chunked<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    payload: &crate::backend::Payload,
    max_pdu_length: usize,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let file = match payload {
        crate::backend::Payload::Memory(bytes) => {
            return send_data_chunked(assoc, ctx_id, bytes.clone(), max_pdu_length);
        }
        crate::backend::Payload::File(file) => file,
    };
    let chunk_size = max_pdu_length.saturating_sub(6).max(512);
    let total = file.len();
    if total == 0 {
        return send_data(assoc, ctx_id, vec![]);
    }
    let mut pos = 0u64;
    while pos < total {
        let block = file
            .read_vec(pos, crate::backend::FILE_CHUNK.max(chunk_size))
            .map_err(|e| anyhow!("Failed to read instance file: {e}"))?;
        pos += block.len() as u64;
        let mut pdvs = block.chunks(chunk_size).peekable();
        while let Some(pdv) = pdvs.next() {
            let is_last = pos == total && pdvs.peek().is_none();
            assoc.send(&Pdu::PData { data: vec![PDataValue {
                presentation_context_id: ctx_id, value_type: PDataValueType::Data,
                is_last, data: pdv.to_vec(),
            }] }).map_err(|e| anyhow!("Failed to send data PDV chunk: {}", e))?;
        }
    }
    debug!(ctx_id, total_bytes = total, "Sent chunked data PDVs from file");
    Ok(())
}

// ── Dataset codec ─────────────────────────────────────────────────────────────

pub(crate) fn decode_dataset(data: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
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

/// Pixel Data (7FE0,0010).
const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);

/// Re-encode a dataset from transfer syntax `from` to `to` — the one an
/// association accepted for it. The bytes pass through untouched when the
/// two are the same.
///
/// Pixel data changes only between RLE Lossless and a native syntax, decoded
/// or encoded by [`rle`] (plan 49). Any other pixel data compressed under
/// `from`, or that would have to be under `to`, is refused rather than its
/// fragments written under a syntax that does not allow them. A dataset
/// without pixel data transcodes between any two syntaxes.
pub(crate) fn transcode_dataset(bytes: Bytes, from: &str, to: &str) -> Result<Bytes> {
    let (from, to) = (from.trim_end_matches('\0'), to.trim_end_matches('\0'));
    if from == to {
        return Ok(bytes);
    }
    let mut obj = decode_dataset(&bytes, from).context("transcode failed")?;
    let encapsulated = |ts: &str| {
        TransferSyntaxRegistry.get(ts).is_some_and(|ts| ts.is_encapsulated_pixel_data())
    };
    if obj.element_opt(PIXEL_DATA).ok().flatten().is_some() {
        match (encapsulated(from), encapsulated(to)) {
            (false, false) => {}
            (true, false) if from == rle::RLE_LOSSLESS => {
                rle_to_native(&mut obj).with_context(|| format!("transcode failed: RLE to {to}"))?
            }
            (false, true) if to == rle::RLE_LOSSLESS => {
                native_to_rle(&mut obj).with_context(|| format!("transcode failed: {from} to RLE"))?
            }
            _ => {
                return Err(anyhow!(
                    "transcode failed: pixel data would need to be decompressed or compressed ({from} to {to})"
                ))
            }
        }
    }
    Ok(encode_dataset(&obj, to).context("transcode failed")?.into())
}

const SAMPLES_PER_PIXEL: Tag = Tag(0x0028, 0x0002);
const PLANAR_CONFIGURATION: Tag = Tag(0x0028, 0x0006);
const NUMBER_OF_FRAMES: Tag = Tag(0x0028, 0x0008);
const ROWS: Tag = Tag(0x0028, 0x0010);
const COLUMNS: Tag = Tag(0x0028, 0x0011);
const BITS_ALLOCATED: Tag = Tag(0x0028, 0x0100);

/// The frame shape and frame count the image pixel attributes declare.
fn pixel_geometry(obj: &InMemDicomObject) -> Result<(rle::Geometry, usize)> {
    let int = |tag: Tag| obj.element_opt(tag).ok().flatten().and_then(|e| e.to_int::<u32>().ok());
    let need = |tag: Tag, name: &str| int(tag).ok_or_else(|| anyhow!("{name} is missing"));
    let rows = need(ROWS, "Rows")? as usize;
    let columns = need(COLUMNS, "Columns")? as usize;
    let bits_allocated = need(BITS_ALLOCATED, "Bits Allocated")?;
    let samples = int(SAMPLES_PER_PIXEL).unwrap_or(1) as usize;
    let frames = int(NUMBER_OF_FRAMES).unwrap_or(1).max(1) as usize;
    let bits_allocated = u16::try_from(bits_allocated).map_err(|_| anyhow!("Bits Allocated {bits_allocated}"))?;
    Ok((rle::Geometry { pixels: rows * columns, samples, bits_allocated }, frames))
}

/// Replace RLE fragments — one per frame (PS3.5 A.4.2) — with native pixel
/// data. Photometric Interpretation and Lossy Image Compression stay: RLE
/// is lossless and decodes to the stored colour space.
fn rle_to_native(obj: &mut InMemDicomObject) -> Result<()> {
    let (geometry, frames) = pixel_geometry(obj)?;
    let element = obj.element(PIXEL_DATA).map_err(|e| anyhow!("{e}"))?;
    let fragments = element.value().fragments().ok_or_else(|| anyhow!("pixel data is not encapsulated"))?;
    if fragments.len() != frames {
        return Err(anyhow!("{} fragment(s) for {frames} frame(s); RLE has one per frame", fragments.len()));
    }
    let native = rle::decode_frames(fragments.iter().map(Vec::as_slice), geometry, rle::max_decoded_bytes())?;
    let vr = if geometry.bits_allocated > 8 { VR::OW } else { VR::OB };
    obj.put(DataElement::new(PIXEL_DATA, vr, PrimitiveValue::from(native)));
    if geometry.samples > 1 {
        obj.put(DataElement::new(PLANAR_CONFIGURATION, VR::US, PrimitiveValue::from(0u16)));
    }
    Ok(())
}

/// Replace native pixel data with RLE fragments, one per frame, and a
/// filled Basic Offset Table.
fn native_to_rle(obj: &mut InMemDicomObject) -> Result<()> {
    use dicom_core::value::{PixelFragmentSequence, Value};

    let (geometry, frames) = pixel_geometry(obj)?;
    let planar = obj
        .element_opt(PLANAR_CONFIGURATION).ok().flatten()
        .and_then(|e| e.to_int::<u16>().ok())
        .unwrap_or(0);
    if geometry.samples > 1 && planar != 0 {
        return Err(anyhow!("Planar Configuration {planar} is not encoded"));
    }
    let native = obj.element(PIXEL_DATA).map_err(|e| anyhow!("{e}"))?
        .to_bytes().map_err(|e| anyhow!("cannot read pixel data: {e}"))?;
    let fragments = rle::encode_frames(&native, frames, geometry)?;
    let mut offsets = Vec::with_capacity(fragments.len());
    let mut at = 0u32;
    for fragment in &fragments {
        offsets.push(at);
        // Each item: an 8-byte header, then the fragment.
        at += 8 + fragment.len() as u32;
    }
    obj.put(DataElement::new(
        PIXEL_DATA,
        VR::OB,
        Value::PixelSequence(PixelFragmentSequence::new(offsets, fragments)),
    ));
    Ok(())
}

pub(crate) fn encode_dataset(obj: &InMemDicomObject, ts_uid: &str) -> Result<Vec<u8>> {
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
///
/// Uses a token-level read that stops as soon as both UIDs are seen or the
/// top-level tag order has passed (0020,000E) — datasets are tag-ordered, so
/// this terminates long before PixelData instead of decoding the whole
/// instance just to record two identifiers.
pub(crate) fn extract_transfer_uids(data: &[u8], ts: &str) -> (String, String) {
    use dicom_parser::dataset::{read::DataSetReader, DataToken};

    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);

    let ts = TransferSyntaxRegistry.get(ts)
        .or_else(|| TransferSyntaxRegistry.get(EXPLICIT_VR_LE));
    let Some(ts) = ts else { return (String::new(), String::new()) };
    let Ok(reader) = DataSetReader::new_with_ts(std::io::Cursor::new(data), ts) else {
        return (String::new(), String::new());
    };

    let mut study = String::new();
    let mut series = String::new();
    let mut depth = 0usize; // only top-level (depth 0) elements count
    let mut pending: Option<Tag> = None; // wanted tag whose value token comes next

    for token in reader {
        let Ok(token) = token else { break };
        match token {
            DataToken::SequenceStart { tag, .. } => {
                if depth == 0 && tag > SERIES_UID {
                    break;
                }
                depth += 1;
            }
            DataToken::PixelSequenceStart => break, // encapsulated PixelData — past the UIDs
            DataToken::SequenceEnd => depth = depth.saturating_sub(1),
            DataToken::ElementHeader(header) => {
                pending = None;
                if depth == 0 {
                    if header.tag > SERIES_UID {
                        break;
                    }
                    if header.tag == STUDY_UID || header.tag == SERIES_UID {
                        pending = Some(header.tag);
                    }
                }
            }
            DataToken::PrimitiveValue(value) => {
                if let Some(tag) = pending.take() {
                    let s = value.to_str().trim().trim_end_matches('\0').to_string();
                    if tag == STUDY_UID { study = s } else { series = s }
                    if !study.is_empty() && !series.is_empty() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    (study, series)
}

/// The patient, study and accession an audit record names, read from the
/// dataset header like [`extract_transfer_uids`]. Empty when the dataset
/// cannot be read.
pub(crate) fn audit_ids(data: &[u8], ts: &str) -> crate::audit::context::InstanceIds {
    use crate::audit::context::{InstanceIds, ID_TAGS, ID_TAGS_END};
    read_sparse_dataset(data, ts, &ID_TAGS, ID_TAGS_END)
        .map(|obj| InstanceIds::from_object(&obj))
        .unwrap_or_default()
}

/// How much of a dataset [`instance_ids`] reads: patient and study sit near
/// its start, and a file-backed instance should not cost a megabyte per audit
/// record.
const AUDIT_PROBE: usize = 64 * 1024;

/// [`audit_ids`] of a retrieved instance, from the start of its payload.
pub(crate) fn instance_ids(data: &crate::backend::InstanceData) -> crate::audit::context::InstanceIds {
    data.payload
        .head(AUDIT_PROBE)
        .map(|head| audit_ids(&head, &data.transfer_syntax))
        .unwrap_or_default()
}

/// Read only `wanted` top-level elements from a dataset.
///
/// Built on the lazy token reader: every other value — including sequence
/// contents such as RT Structure Set contour data — is skipped without being
/// materialized, and the read stops once the top-level tag order passes
/// `stop_after` or encapsulated PixelData begins. The returned object carries
/// just the wanted elements: enough for metadata extraction at a cost
/// proportional to the header region, not the instance size.
pub(crate) fn read_sparse_dataset(
    data: &[u8],
    ts_uid: &str,
    wanted: &[Tag],
    stop_after: Tag,
) -> Result<InMemDicomObject> {
    use dicom_parser::dataset::{lazy_read::LazyDataSetReader, DataToken, LazyDataToken};

    let ts = TransferSyntaxRegistry.get(ts_uid)
        .or_else(|| TransferSyntaxRegistry.get(EXPLICIT_VR_LE))
        .ok_or_else(|| anyhow!("No transfer syntax available for sparse read"))?;
    let mut reader = LazyDataSetReader::new_with_ts(std::io::Cursor::new(data), ts)
        .map_err(|e| anyhow!("Failed to open dataset reader: {e}"))?;

    let mut obj = InMemDicomObject::new_empty();
    let mut depth = 0usize; // only top-level (depth 0) elements are collected
    let mut want_value = false; // the last top-level header was a wanted tag

    while let Some(token) = reader.advance() {
        let token = token.map_err(|e| anyhow!("Dataset read error: {e}"))?;
        match token {
            LazyDataToken::SequenceStart { tag, .. } => {
                if depth == 0 && tag > stop_after {
                    break;
                }
                depth += 1;
                want_value = false;
            }
            LazyDataToken::PixelSequenceStart => break, // encapsulated PixelData
            LazyDataToken::SequenceEnd => depth = depth.saturating_sub(1),
            LazyDataToken::ElementHeader(header) => {
                if depth == 0 && header.tag > stop_after {
                    break;
                }
                // SpecificCharacterSet must always be *read*, never skipped:
                // decoding its CS value is what switches the stateful
                // decoder's text codec for all subsequent string values.
                const SPECIFIC_CHARACTER_SET: Tag = Tag(0x0008, 0x0005);
                want_value = depth == 0
                    && (header.tag == SPECIFIC_CHARACTER_SET || wanted.contains(&header.tag));
            }
            token @ LazyDataToken::LazyValue { .. } => {
                if want_value {
                    want_value = false;
                    let LazyDataToken::LazyValue { header, .. } = &token else { unreachable!() };
                    let (tag, vr) = (header.tag, header.vr);
                    if let DataToken::PrimitiveValue(value) = token
                        .into_owned()
                        .map_err(|e| anyhow!("Failed to read element value: {e}"))?
                    {
                        obj.put(DataElement::new(tag, vr, value));
                    }
                } else {
                    // Consume without materializing (a seek in the source).
                    token.skip().map_err(|e| anyhow!("Failed to skip element value: {e}"))?;
                }
            }
            token @ LazyDataToken::LazyItemValue { .. } => {
                token.skip().map_err(|e| anyhow!("Failed to skip item value: {e}"))?;
            }
            _ => want_value = false, // ItemStart / ItemEnd
        }
    }
    Ok(obj)
}

#[cfg(test)]
mod tests {
    use dicom_core::value::DataSetSequence;

    use super::*;

    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);

    fn uid_elem(tag: Tag, uid: &str) -> DataElement<InMemDicomObject> {
        DataElement::new(tag, VR::UI, PrimitiveValue::Str(uid.to_string()))
    }

    fn dataset_with_uids_and_pixel_data() -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(Tag(0x0008, 0x0018), "1.2.3.4.5"));
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        obj.put(uid_elem(SERIES_UID, "1.2.3.4"));
        obj.put(DataElement::new(
            Tag(0x7FE0, 0x0010),
            VR::OB,
            PrimitiveValue::from(vec![0u8; 1_000_000]),
        ));
        encode_dataset(&obj, EXPLICIT_VR_LE).expect("encode dataset")
    }

    const JPEG_BASELINE: &str = "1.2.840.10008.1.2.4.50";

    /// A dataset whose pixel data is compressed: one JPEG fragment.
    fn encapsulated_image() -> Vec<u8> {
        use dicom_core::value::{PixelFragmentSequence, Value};
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        obj.put(DataElement::new(
            PIXEL_DATA,
            VR::OB,
            Value::PixelSequence(PixelFragmentSequence::new(vec![], vec![vec![0xFF, 0xD8, 0xFF, 0xD9]])),
        ));
        encode_dataset(&obj, JPEG_BASELINE).expect("encode dataset")
    }

    #[test]
    fn transcoding_between_native_syntaxes_reencodes_the_dataset() {
        let implicit = transcode_dataset(dataset_with_uids_and_pixel_data().into(), EXPLICIT_VR_LE, IMPLICIT_VR_LE)
            .unwrap();
        let obj = decode_dataset(&implicit, IMPLICIT_VR_LE).unwrap();
        assert_eq!(obj.element(STUDY_UID).unwrap().to_str().unwrap(), "1.2.3");
        assert_eq!(obj.element(PIXEL_DATA).unwrap().to_bytes().unwrap().len(), 1_000_000);
    }

    #[test]
    fn the_same_syntax_passes_the_bytes_through_untouched() {
        let bytes = Bytes::from(encapsulated_image());
        let out = transcode_dataset(bytes.clone(), JPEG_BASELINE, JPEG_BASELINE).unwrap();
        assert_eq!(out.as_ptr(), bytes.as_ptr());
    }

    /// Re-encoding would write the JPEG fragments under a syntax that does
    /// not allow them: an invalid dataset the destination would store.
    #[test]
    fn compressed_pixel_data_is_never_rewritten_under_a_native_syntax() {
        for to in [EXPLICIT_VR_LE, IMPLICIT_VR_LE] {
            let err = transcode_dataset(encapsulated_image().into(), JPEG_BASELINE, to).unwrap_err();
            assert!(err.to_string().contains("decompressed or compressed"), "{err}");
        }
    }

    #[test]
    fn native_pixel_data_is_never_labelled_compressed() {
        let err = transcode_dataset(dataset_with_uids_and_pixel_data().into(), EXPLICIT_VR_LE, JPEG_BASELINE)
            .unwrap_err();
        assert!(err.to_string().contains("decompressed or compressed"), "{err}");
    }

    /// Without pixel data a compressed syntax is just Explicit VR LE, so the
    /// dataset transcodes like any other.
    #[test]
    fn a_dataset_without_pixel_data_transcodes_from_a_compressed_syntax() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        let bytes = encode_dataset(&obj, JPEG_BASELINE).unwrap();
        let implicit = transcode_dataset(bytes.into(), JPEG_BASELINE, IMPLICIT_VR_LE).unwrap();
        let obj = decode_dataset(&implicit, IMPLICIT_VR_LE).unwrap();
        assert_eq!(obj.element(STUDY_UID).unwrap().to_str().unwrap(), "1.2.3");
    }

    // ── Plan 49: RLE Lossless ⇄ native ──────────────────────────────────────

    const RLE: &str = "1.2.840.10008.1.2.5";

    /// An image with `frames` frames of `native` pixel data, encoded under
    /// `ts`: native as is, RLE through the gateway's own encoder.
    fn image_dataset(rows: u16, columns: u16, samples: u16, bits: u16, frames: u32, native: &[u8], ts: &str) -> Vec<u8> {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        for (tag, value) in [
            (ROWS, rows), (COLUMNS, columns), (SAMPLES_PER_PIXEL, samples),
            (BITS_ALLOCATED, bits), (Tag(0x0028, 0x0101), bits), (Tag(0x0028, 0x0102), bits - 1),
        ] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
        }
        if samples == 3 {
            obj.put(DataElement::new(PLANAR_CONFIGURATION, VR::US, PrimitiveValue::from(0u16)));
        }
        obj.put(DataElement::new(NUMBER_OF_FRAMES, VR::IS, PrimitiveValue::from(frames.to_string())));
        let vr = if bits > 8 { VR::OW } else { VR::OB };
        let mut padded = native.to_vec();
        if padded.len() % 2 == 1 {
            padded.push(0);
        }
        obj.put(DataElement::new(PIXEL_DATA, vr, PrimitiveValue::from(padded)));
        let native_bytes = encode_dataset(&obj, EXPLICIT_VR_LE).unwrap();
        if ts == RLE {
            transcode_dataset(native_bytes.into(), EXPLICIT_VR_LE, RLE).unwrap().to_vec()
        } else {
            native_bytes
        }
    }

    fn pixel_bytes(bytes: &[u8], ts: &str) -> Vec<u8> {
        decode_dataset(bytes, ts).unwrap().element(PIXEL_DATA).unwrap().to_bytes().unwrap().into_owned()
    }

    #[test]
    fn rle_transcodes_to_native_bit_exact() {
        // (rows, columns, samples, bits, frames)
        for (rows, columns, samples, bits, frames) in [
            (3u16, 5u16, 1u16, 1u16, 1u32), // 15 px: not a multiple of 8
            (4, 4, 1, 1, 1),
            (3, 5, 1, 1, 3), // frames 2 and 3 start mid-byte
            (8, 8, 1, 8, 2),
            (5, 7, 1, 16, 2),
            (4, 3, 3, 8, 2),
        ] {
            let pixels = rows as usize * columns as usize;
            let bit_len = frames as usize * pixels * samples as usize * bits as usize;
            let mut native: Vec<u8> = (0..bit_len.div_ceil(8)).map(|i| (i * 37 % 251) as u8).collect();
            if !bit_len.is_multiple_of(8) {
                *native.last_mut().unwrap() &= (1u8 << (bit_len % 8)) - 1;
            }
            let rle = image_dataset(rows, columns, samples, bits, frames, &native, RLE);
            let rle_obj = decode_dataset(&rle, RLE).unwrap();
            let fragments = rle_obj.element(PIXEL_DATA).unwrap().value().fragments().unwrap().len();
            assert_eq!(fragments, frames as usize, "one fragment per frame");

            for to in [EXPLICIT_VR_LE, IMPLICIT_VR_LE] {
                let out = transcode_dataset(rle.clone().into(), RLE, to).unwrap();
                let mut got = pixel_bytes(&out, to);
                if native.len() % 2 == 1 {
                    assert_eq!(got.pop(), Some(0), "padded to an even length");
                }
                assert_eq!(got, native, "{rows}×{columns} {samples}×{bits} bits, {frames} frame(s), to {to}");
                let obj = decode_dataset(&out, to).unwrap();
                assert_eq!(obj.element(STUDY_UID).unwrap().to_str().unwrap(), "1.2.3");
            }
        }
    }

    #[test]
    fn rle_with_a_fragment_count_unlike_its_frames_is_refused() {
        let native = vec![1u8; 16];
        let mut rle = decode_dataset(&image_dataset(4, 4, 1, 8, 1, &native, RLE), RLE).unwrap();
        rle.put(DataElement::new(NUMBER_OF_FRAMES, VR::IS, PrimitiveValue::from("2")));
        let bytes = encode_dataset(&rle, RLE).unwrap();
        let err = transcode_dataset(bytes.into(), RLE, EXPLICIT_VR_LE).unwrap_err();
        assert!(format!("{err:#}").contains("one per frame"), "{err:#}");
    }

    #[test]
    fn rle_is_not_decoded_past_the_limit() {
        let native = vec![1u8; 64 * 64];
        let rle = image_dataset(64, 64, 1, 8, 1, &native, RLE);
        crate::codec::rle::set_max_decoded_bytes(1024);
        let result = transcode_dataset(rle.clone().into(), RLE, EXPLICIT_VR_LE);
        crate::codec::rle::set_max_decoded_bytes(256 << 20);
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("max_decoded_bytes"), "{err:#}");
    }

    #[test]
    fn rle_to_another_compressed_syntax_is_still_refused() {
        let rle = image_dataset(4, 4, 1, 8, 1, &[3u8; 16], RLE);
        let err = transcode_dataset(rle.into(), RLE, JPEG_BASELINE).unwrap_err();
        assert!(err.to_string().contains("decompressed or compressed"), "{err}");
    }

    #[test]
    fn audit_ids_reads_patient_and_study_from_the_header() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(Tag(0x0008, 0x0050), VR::SH, PrimitiveValue::from("ACC1")));
        obj.put(DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from("Doe^Jane")));
        obj.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OB, PrimitiveValue::from(vec![0u8; 1024])));
        let ids = audit_ids(&encode_dataset(&obj, EXPLICIT_VR_LE).unwrap(), EXPLICIT_VR_LE);
        assert_eq!(ids.study_uid, "1.2.3");
        assert_eq!(ids.accession.as_deref(), Some("ACC1"));
        let patient = ids.patient.expect("patient");
        assert_eq!((patient.id.as_str(), patient.name.as_deref()), ("P1", Some("Doe^Jane")));
        assert_eq!(audit_ids(b"not a dataset", EXPLICIT_VR_LE), Default::default());
    }

    #[test]
    fn extract_transfer_uids_finds_both_uids() {
        let bytes = dataset_with_uids_and_pixel_data();
        let (study, series) = extract_transfer_uids(&bytes, EXPLICIT_VR_LE);
        assert_eq!(study, "1.2.3");
        assert_eq!(series, "1.2.3.4");
    }

    /// Pins the early termination: the read must stop once both UIDs are seen,
    /// so a dataset truncated inside PixelData (which a full parse rejects)
    /// still yields the UIDs.
    #[test]
    fn extract_transfer_uids_stops_before_truncated_pixel_data() {
        let bytes = dataset_with_uids_and_pixel_data();
        let truncated = &bytes[..bytes.len() - 500_000];
        let (study, series) = extract_transfer_uids(truncated, EXPLICIT_VR_LE);
        assert_eq!(study, "1.2.3");
        assert_eq!(series, "1.2.3.4");
    }

    /// UIDs nested inside sequence items must not leak into the result
    /// (parity with the previous top-level `element_opt` lookup).
    #[test]
    fn extract_transfer_uids_ignores_uids_nested_in_sequences() {
        let mut item = InMemDicomObject::new_empty();
        item.put(uid_elem(SERIES_UID, "9.9.9"));
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(
            Tag(0x0008, 0x1115), // ReferencedSeriesSequence — sorts before the UIDs
            VR::SQ,
            DataSetSequence::from(vec![item]),
        ));
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        let bytes = encode_dataset(&obj, EXPLICIT_VR_LE).expect("encode dataset");

        let (study, series) = extract_transfer_uids(&bytes, EXPLICIT_VR_LE);
        assert_eq!(study, "1.2.3");
        assert_eq!(series, "", "nested SeriesInstanceUID must not be reported");
    }

    #[test]
    fn extract_transfer_uids_malformed_returns_empty() {
        let (study, series) = extract_transfer_uids(b"garbage bytes here", EXPLICIT_VR_LE);
        assert!(study.is_empty());
        assert!(series.is_empty());
    }

    #[test]
    fn extract_transfer_uids_unknown_ts_falls_back_to_explicit_vr_le() {
        let bytes = dataset_with_uids_and_pixel_data();
        let (study, series) = extract_transfer_uids(&bytes, "1.2.3.999.not.a.ts");
        assert_eq!(study, "1.2.3");
        assert_eq!(series, "1.2.3.4");
    }

    // ── read_sparse_dataset ───────────────────────────────────────────────────

    /// Wanted top-level elements survive; the read stops before PixelData —
    /// pinned by truncating the encoding inside the pixel payload, which a
    /// full parse rejects.
    #[test]
    fn read_sparse_dataset_extracts_wanted_and_stops_before_pixel_data() {
        const TREATMENT_SITE: Tag = Tag(0x3010, 0x0077);
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(Tag(0x0008, 0x0016), "1.2.840.10008.5.1.4.1.1.481.3"));
        obj.put(uid_elem(Tag(0x0008, 0x0018), "1.2.3.4.5"));
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        obj.put(uid_elem(SERIES_UID, "1.2.3.4"));
        obj.put(DataElement::new(
            TREATMENT_SITE,
            VR::LO,
            PrimitiveValue::Str("PELVIS".to_string()),
        ));
        obj.put(DataElement::new(
            Tag(0x7FE0, 0x0010),
            VR::OB,
            PrimitiveValue::from(vec![0u8; 1_000_000]),
        ));
        let bytes = encode_dataset(&obj, EXPLICIT_VR_LE).expect("encode");
        let truncated = &bytes[..bytes.len() - 500_000];

        let wanted = [
            Tag(0x0008, 0x0016),
            Tag(0x0008, 0x0018),
            STUDY_UID,
            SERIES_UID,
            TREATMENT_SITE,
        ];
        let sparse =
            read_sparse_dataset(truncated, EXPLICIT_VR_LE, &wanted, TREATMENT_SITE).unwrap();
        for tag in wanted {
            assert_eq!(
                sparse.element(tag).unwrap().to_str().unwrap(),
                obj.element(tag).unwrap().to_str().unwrap(),
                "mismatch at {tag}",
            );
        }
        assert!(sparse.element(Tag(0x7FE0, 0x0010)).is_err(), "PixelData must not be read");
    }

    /// Sequence payloads (contour-data shaped) are skipped without being
    /// materialized, and wanted tags *after* the sequence are still found;
    /// a wanted tag nested inside the sequence must not leak to top level.
    #[test]
    fn read_sparse_dataset_skips_sequence_payloads() {
        const CONTOUR_DATA: Tag = Tag(0x3006, 0x0050);
        const TREATMENT_SITE: Tag = Tag(0x3010, 0x0077);

        let mut item = InMemDicomObject::new_empty();
        item.put(DataElement::new(
            CONTOUR_DATA,
            VR::DS,
            PrimitiveValue::Str("1.0\\".repeat(10_000)), // ~40 KB payload
        ));
        let mut obj = InMemDicomObject::new_empty();
        obj.put(uid_elem(STUDY_UID, "1.2.3"));
        obj.put(DataElement::new(
            Tag(0x3006, 0x0039), // ROIContourSequence
            VR::SQ,
            DataSetSequence::from(vec![item]),
        ));
        obj.put(DataElement::new(
            TREATMENT_SITE,
            VR::LO,
            PrimitiveValue::Str("PELVIS".to_string()),
        ));
        let bytes = encode_dataset(&obj, EXPLICIT_VR_LE).expect("encode");

        let wanted = [STUDY_UID, CONTOUR_DATA, TREATMENT_SITE];
        let sparse =
            read_sparse_dataset(&bytes, EXPLICIT_VR_LE, &wanted, TREATMENT_SITE).unwrap();
        assert_eq!(sparse.element(STUDY_UID).unwrap().to_str().unwrap().trim(), "1.2.3");
        assert_eq!(sparse.element(TREATMENT_SITE).unwrap().to_str().unwrap(), "PELVIS");
        assert!(
            sparse.element(CONTOUR_DATA).is_err(),
            "nested sequence value must not be collected at top level"
        );
    }
}
