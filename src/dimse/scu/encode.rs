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
//! Low-level DICOM binary helpers: Implicit VR Little Endian encoding for
//! DIMSE command sets and identifier datasets, plus response command parsing.
//!
//! We encode manually here rather than going through dicom-object so that the
//! command and identifier bytes are produced with zero ambiguity and no
//! dependency on higher-level serialisation APIs.

use std::io::{Cursor, Read, Write};

use dicom_object::InMemDicomObject;
use dicom_ul::{association::CloseSocket, ClientAssociation};
use tracing::debug;

use crate::dimse::{
    scp::pdu::{decode_dataset, encode_dataset},
    IMPLICIT_VR_LE,
};
use crate::error::{GatewayError, Result};

// ─── Encoding ────────────────────────────────────────────────────────────────

/// Encode a single DICOM data element in Implicit VR LE.
///
/// The value is zero-padded to an even byte count as required by the standard
/// (strictly the padding byte should be 0x20 for string VRs and 0x00 for
/// binary/UI VRs, but 0x00 is always accepted by real-world PACS).
pub fn encode_element(group: u16, elem: u16, value: &[u8]) -> Vec<u8> {
    let mut padded = value.to_vec();
    if !padded.len().is_multiple_of(2) {
        padded.push(0x00);
    }
    let len = padded.len() as u32;
    let mut buf = Vec::with_capacity(8 + padded.len());
    buf.extend_from_slice(&group.to_le_bytes());
    buf.extend_from_slice(&elem.to_le_bytes());
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(&padded);
    buf
}

/// Encode a DIMSE **command** dataset.
///
/// The command group length element (0000,0000) is computed automatically and
/// prepended as the very first element, as required by PS3.7 §9.3.
pub fn encode_command_dataset(elements: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
    // Sort by tag (ascending) — commands are typically already sorted, but be safe.
    let mut sorted = elements.to_vec();
    sorted.sort_by_key(|(g, e, _)| (*g as u32) << 16 | (*e as u32));

    // Encode all elements without the group-length element.
    let mut body: Vec<u8> = sorted.iter()
        .flat_map(|(g, e, v)| encode_element(*g, *e, v))
        .collect();

    // (0000,0000) CommandGroupLength = byte length of all *other* elements.
    let group_length_elem = encode_element(0x0000, 0x0000, &(body.len() as u32).to_le_bytes());

    let mut result = group_length_elem;
    result.append(&mut body);
    result
}

/// Encode a regular (non-command) **identifier** dataset.
/// Elements are sorted by tag; no group-length element is added.
pub fn encode_identifier_dataset(elements: &[(u16, u16, Vec<u8>)]) -> Vec<u8> {
    let mut sorted = elements.to_vec();
    sorted.sort_by_key(|(g, e, _)| (*g as u32) << 16 | (*e as u32));
    // Stable sort preserves insertion order for equal keys, so the first
    // occurrence of a tag wins (caller-supplied filter values come before
    // empty return-attribute placeholders).
    let mut seen = std::collections::HashSet::new();
    sorted.retain(|(g, e, _)| seen.insert((*g as u32) << 16 | (*e as u32)));
    sorted.iter()
        .flat_map(|(g, e, v)| encode_element(*g, *e, v))
        .collect()
}

/// Re-encode an identifier built by [`encode_identifier_dataset`] (Implicit
/// VR LE) for the transfer syntax the PACS accepted on context `pc_id`. A
/// PACS that accepted Explicit VR LE misreads Implicit bytes; some reset the
/// connection.
pub fn identifier_for_context<S: Read + Write + CloseSocket>(
    assoc: &ClientAssociation<S>,
    pc_id: u8,
    identifier: Vec<u8>,
) -> Result<Vec<u8>> {
    let ts_uid = accepted_syntax(assoc, pc_id);
    if ts_uid == IMPLICIT_VR_LE || identifier.is_empty() {
        return Ok(identifier);
    }
    let obj = decode_dataset(&identifier, IMPLICIT_VR_LE)
        .and_then(|obj| encode_dataset(&obj, ts_uid))
        .map_err(|e| GatewayError::DicomParse(format!("{e:#}")))?;
    debug!(ts_uid, len = obj.len(), "Re-encoded identifier for the accepted transfer syntax");
    Ok(obj)
}

/// A request identifier, as its caller has it.
pub enum Identifier<'a> {
    /// Built as bytes by [`encode_identifier_dataset`] (Implicit VR LE).
    Implicit(Vec<u8>),
    /// A dataset not yet encoded — a QIDO search, translated.
    Object(&'a InMemDicomObject),
}

/// Encode `identifier` once, in the transfer syntax the PACS accepted on
/// context `pc_id`.
pub fn encode_for_context<S: Read + Write + CloseSocket>(
    assoc: &ClientAssociation<S>,
    pc_id: u8,
    identifier: Identifier<'_>,
) -> Result<Vec<u8>> {
    match identifier {
        Identifier::Implicit(bytes) => identifier_for_context(assoc, pc_id, bytes),
        Identifier::Object(obj) => {
            let ts_uid = accepted_syntax(assoc, pc_id);
            encode_dataset(obj, ts_uid).map_err(|e| GatewayError::DicomParse(format!("{e:#}")))
        }
    }
}

/// The transfer syntax the PACS accepted on context `pc_id`.
fn accepted_syntax<S: Read + Write + CloseSocket>(assoc: &ClientAssociation<S>, pc_id: u8) -> &str {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == pc_id)
        .map(|pc| pc.transfer_syntax.trim_end_matches(['\0', ' ']))
        .unwrap_or(IMPLICIT_VR_LE)
}

// ─── Value helpers ────────────────────────────────────────────────────────────

/// Encode a string VR (CS, LO, SH, PN, …). Space-padded to even length.
pub fn encode_str(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    if !bytes.len().is_multiple_of(2) {
        bytes.push(b' ');
    }
    bytes
}

/// Encode a UI VR (UID). Null-padded to even length per PS3.5 §6.2.
pub fn encode_uid(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    if !bytes.len().is_multiple_of(2) {
        bytes.push(0x00);
    }
    bytes
}

/// Return an empty value — used for "return this attribute" without matching.
pub fn encode_empty() -> Vec<u8> {
    Vec::new()
}

/// Encode a US (Unsigned Short) value.
pub fn encode_us(value: u16) -> Vec<u8> {
    value.to_le_bytes().to_vec()
}

// ─── Parsing ─────────────────────────────────────────────────────────────────

/// Parse a C-FIND-RSP (or any DIMSE response) command set encoded in Implicit
/// VR LE and extract the `Status` (0000,0900) and whether a dataset follows
/// (`CommandDataSetType` (0000,0800) ≠ 0x0101).
///
/// Returns `(status_code, has_dataset)`.
/// Number of Failed Sub-operations (0000,1022) of a C-GET / C-MOVE response;
/// 0 when the element is absent.
pub fn parse_failed_suboperations(cmd_bytes: &[u8]) -> std::io::Result<u16> {
    let mut cursor = Cursor::new(cmd_bytes);
    let mut failed = 0;
    while (cursor.position() as usize) < cmd_bytes.len() {
        let group  = read_u16_le(&mut cursor)?;
        let elem   = read_u16_le(&mut cursor)?;
        let length = read_u32_le(&mut cursor)? as usize;
        let mut value = vec![0u8; length];
        cursor.read_exact(&mut value)?;
        if (group, elem) == (0x0000, 0x1022) && value.len() >= 2 {
            failed = u16::from_le_bytes([value[0], value[1]]);
        }
    }
    Ok(failed)
}

/// Error Comment (0000,0902) of a response command, trimmed; `None` when it is
/// absent, empty, or the command does not parse.
pub fn parse_error_comment(cmd_bytes: &[u8]) -> Option<String> {
    let mut cursor = Cursor::new(cmd_bytes);
    while (cursor.position() as usize) < cmd_bytes.len() {
        let group  = read_u16_le(&mut cursor).ok()?;
        let elem   = read_u16_le(&mut cursor).ok()?;
        let length = read_u32_le(&mut cursor).ok()? as usize;
        let mut value = vec![0u8; length];
        cursor.read_exact(&mut value).ok()?;
        if (group, elem) == (0x0000, 0x0902) {
            let comment = String::from_utf8_lossy(&value).trim_matches([' ', '\0']).to_string();
            return (!comment.is_empty()).then_some(comment);
        }
    }
    None
}

pub fn parse_command_response(cmd_bytes: &[u8]) -> std::io::Result<(u16, bool)> {
    let mut cursor = Cursor::new(cmd_bytes);
    let mut status: u16 = 0xFFFF;
    let mut has_dataset = false;

    while (cursor.position() as usize) < cmd_bytes.len() {
        let group  = read_u16_le(&mut cursor)?;
        let elem   = read_u16_le(&mut cursor)?;
        let length = read_u32_le(&mut cursor)? as usize;

        let mut value = vec![0u8; length];
        cursor.read_exact(&mut value)?;

        match (group, elem) {
            // CommandDataSetType: 0x0101 means no dataset follows
            (0x0000, 0x0800) if value.len() >= 2 => {
                let v = u16::from_le_bytes([value[0], value[1]]);
                has_dataset = v != 0x0101;
            }
            // Status
            (0x0000, 0x0900) if value.len() >= 2 => {
                status = u16::from_le_bytes([value[0], value[1]]);
            }
            _ => {}
        }
    }

    Ok((status, has_dataset))
}

// ─── C-GET / C-STORE command builders ────────────────────────────────────────

/// Build a C-MOVE-RQ command set encoded as Implicit VR LE bytes.
pub fn build_c_move_rq(sop_class: &str, move_destination: &str, message_id: u16) -> Vec<u8> {
    // MoveDestination (0000,0600) is AE VR — space-padded to even length.
    encode_command_dataset(&[
        (0x0000, 0x0002, encode_uid(sop_class)),           // AffectedSOPClassUID
        (0x0000, 0x0100, encode_us(0x0021)),               // CommandField: C-MOVE-RQ
        (0x0000, 0x0110, encode_us(message_id)),           // MessageID
        (0x0000, 0x0600, encode_str(move_destination)),    // MoveDestination
        (0x0000, 0x0700, encode_us(0x0000)),               // Priority: medium
        (0x0000, 0x0800, encode_us(0x0000)),               // CommandDataSetType: dataset follows
    ])
}

/// Build a C-GET-RQ command set encoded as Implicit VR LE bytes.
pub fn build_c_get_rq(sop_class: &str, message_id: u16) -> Vec<u8> {
    encode_command_dataset(&[
        (0x0000, 0x0002, encode_uid(sop_class)),  // AffectedSOPClassUID
        (0x0000, 0x0100, encode_us(0x0010)),       // CommandField: C-GET-RQ
        (0x0000, 0x0110, encode_us(message_id)),   // MessageID
        (0x0000, 0x0700, encode_us(0x0000)),       // Priority: medium
        (0x0000, 0x0800, encode_us(0x0000)),       // CommandDataSetType: dataset follows
    ])
}

/// Build a C-CANCEL-RQ for the request `message_id` (PS3.7 §9.3.2.3): no data
/// set, and no response of its own — the cancelled operation's final response
/// answers it.
pub fn build_c_cancel_rq(message_id: u16) -> Vec<u8> {
    encode_command_dataset(&[
        (0x0000, 0x0100, encode_us(crate::dimse::C_CANCEL_RQ)), // CommandField: C-CANCEL-RQ
        (0x0000, 0x0120, encode_us(message_id)),                // MessageIDBeingRespondedTo
        (0x0000, 0x0800, encode_us(0x0101)),                    // CommandDataSetType: no dataset
    ])
}

/// Build a C-STORE-RQ command set encoded as Implicit VR LE bytes.
///
/// `move_originator`: when this C-STORE is a C-MOVE sub-operation, supply
/// `Some((originator_aet, originator_msg_id))` so that PS3.7 §9.3.5 tags
/// (0000,1030) and (0000,1031) are included, allowing the destination SCP to
/// correlate sub-operations back to the originating C-MOVE request.
pub fn build_c_store_rq(
    sop_class: &str,
    sop_instance: &str,
    message_id: u16,
    move_originator: Option<(&str, u16)>,
) -> Vec<u8> {
    let mut elems = vec![
        (0x0000, 0x0002, encode_uid(sop_class)),      // AffectedSOPClassUID
        (0x0000, 0x0100, encode_us(0x0001)),           // CommandField: C-STORE-RQ
        (0x0000, 0x0110, encode_us(message_id)),       // MessageID
        (0x0000, 0x0700, encode_us(0x0000)),           // Priority: medium
        (0x0000, 0x0800, encode_us(0x0000)),           // CommandDataSetType: dataset follows
        (0x0000, 0x1000, encode_uid(sop_instance)),    // AffectedSOPInstanceUID
    ];
    if let Some((aet, orig_msg_id)) = move_originator {
        elems.push((0x0000, 0x1030, encode_str(aet)));  // MoveOriginatorAET
        elems.push((0x0000, 0x1031, encode_us(orig_msg_id))); // MoveOriginatorMessageID
    }
    encode_command_dataset(&elems)
}

/// Build a C-STORE-RSP command set encoded as Implicit VR LE bytes.
pub fn build_c_store_rsp(
    sop_class: &str,
    sop_instance: &str,
    message_id: u16,
    status: u16,
) -> Vec<u8> {
    encode_command_dataset(&[
        (0x0000, 0x0002, encode_uid(sop_class)),    // AffectedSOPClassUID
        (0x0000, 0x0100, encode_us(0x8001)),         // CommandField: C-STORE-RSP
        (0x0000, 0x0120, encode_us(message_id)),     // MessageIDBeingRespondedTo
        (0x0000, 0x0800, encode_us(0x0101)),         // CommandDataSetType: no dataset
        (0x0000, 0x0900, encode_us(status)),         // Status
        (0x0000, 0x1000, encode_uid(sop_instance)),  // AffectedSOPInstanceUID
    ])
}

// ─── Command field / C-STORE-RQ parsing ──────────────────────────────────────

/// Extract the CommandField (0000,0100) from a raw Implicit VR LE command dataset.
pub fn parse_command_field(cmd_bytes: &[u8]) -> std::io::Result<u16> {
    let mut cursor = Cursor::new(cmd_bytes);
    while (cursor.position() as usize) < cmd_bytes.len() {
        let group  = read_u16_le(&mut cursor)?;
        let elem   = read_u16_le(&mut cursor)?;
        let length = read_u32_le(&mut cursor)? as usize;
        let mut value = vec![0u8; length];
        cursor.read_exact(&mut value)?;
        if group == 0x0000 && elem == 0x0100 && value.len() >= 2 {
            return Ok(u16::from_le_bytes([value[0], value[1]]));
        }
    }
    Ok(0xFFFF)
}

/// Parse a C-STORE-RQ command and extract
/// `(sop_class_uid, sop_instance_uid, message_id)`.
pub fn parse_c_store_rq_command(
    cmd_bytes: &[u8],
) -> std::io::Result<(String, String, u16, Option<u16>)> {
    let mut cursor = Cursor::new(cmd_bytes);
    let mut sop_class    = String::new();
    let mut sop_instance = String::new();
    let mut message_id   = 0u16;
    // Move Originator Message ID (0000,1031): type 3, so a PACS delivering
    // C-MOVE sub-operations may leave it out. It is what tells the sub-operation
    // of one move from another's on a shared listener.
    let mut move_originator_id = None;
    while (cursor.position() as usize) < cmd_bytes.len() {
        let group  = read_u16_le(&mut cursor)?;
        let elem   = read_u16_le(&mut cursor)?;
        let length = read_u32_le(&mut cursor)? as usize;
        let mut value = vec![0u8; length];
        cursor.read_exact(&mut value)?;
        match (group, elem) {
            (0x0000, 0x0002) => {
                sop_class = String::from_utf8_lossy(&value)
                    .trim_end_matches('\0').trim().to_string();
            }
            (0x0000, 0x0110) if value.len() >= 2 => {
                message_id = u16::from_le_bytes([value[0], value[1]]);
            }
            (0x0000, 0x1031) if value.len() >= 2 => {
                move_originator_id = Some(u16::from_le_bytes([value[0], value[1]]));
            }
            (0x0000, 0x1000) => {
                sop_instance = String::from_utf8_lossy(&value)
                    .trim_end_matches('\0').trim().to_string();
            }
            _ => {}
        }
    }
    Ok((sop_class, sop_instance, message_id, move_originator_id))
}

// ─── Internal byte-reading helpers ───────────────────────────────────────────

fn read_u16_le(cur: &mut Cursor<&[u8]>) -> std::io::Result<u16> {
    let mut buf = [0u8; 2];
    cur.read_exact(&mut buf)?;
    Ok(u16::from_le_bytes(buf))
}

fn read_u32_le(cur: &mut Cursor<&[u8]>) -> std::io::Result<u32> {
    let mut buf = [0u8; 4];
    cur.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── encode_str ────────────────────────────────────────────────────────────

    #[test]
    fn encode_str_odd_padded_with_space() {
        assert_eq!(encode_str("ABC"), b"ABC ");
    }

    #[test]
    fn encode_str_even_unchanged() {
        assert_eq!(encode_str("CT"), b"CT");
    }

    #[test]
    fn encode_str_empty() {
        assert_eq!(encode_str(""), b"");
    }

    // ── encode_uid ────────────────────────────────────────────────────────────

    #[test]
    fn encode_uid_odd_padded_with_null() {
        let r = encode_uid("1.2.3"); // 5 bytes → 6
        assert_eq!(r.len(), 6);
        assert_eq!(r[5], 0x00);
    }

    #[test]
    fn encode_uid_even_unchanged() {
        assert_eq!(encode_uid("1.2.34"), b"1.2.34"); // 6 bytes → unchanged
    }

    // ── encode_element ────────────────────────────────────────────────────────

    #[test]
    fn encode_element_tag_length_value() {
        let bytes = encode_element(0x0008, 0x0060, b"CT");
        assert_eq!(bytes.len(), 10); // 4 tag + 4 len + 2 value
        assert_eq!(&bytes[0..2], &0x0008u16.to_le_bytes());
        assert_eq!(&bytes[2..4], &0x0060u16.to_le_bytes());
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 2);
        assert_eq!(&bytes[8..10], b"CT");
    }

    #[test]
    fn encode_element_pads_odd_value_to_even() {
        let bytes = encode_element(0x0010, 0x0010, b"DOE"); // 3 bytes → 4
        assert_eq!(bytes.len(), 12); // 8 + 4
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), 4);
        assert_eq!(&bytes[8..11], b"DOE");
        assert_eq!(bytes[11], 0x00);
    }

    // ── encode_identifier_dataset ─────────────────────────────────────────────

    #[test]
    fn encode_identifier_dataset_sorted_by_tag() {
        let elems = vec![
            (0x0020u16, 0x000Du16, encode_str("1.2.3")), // StudyInstanceUID — larger tag
            (0x0008u16, 0x0060u16, encode_str("CT")),     // Modality — smaller tag first
        ];
        let bytes = encode_identifier_dataset(&elems);
        let first_group = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let first_elem  = u16::from_le_bytes(bytes[2..4].try_into().unwrap());
        assert_eq!((first_group, first_elem), (0x0008, 0x0060));
    }

    #[test]
    fn encode_identifier_dataset_empty() {
        assert_eq!(encode_identifier_dataset(&[]).len(), 0);
    }

    // ── encode_command_dataset ────────────────────────────────────────────────

    #[test]
    fn encode_command_dataset_first_element_is_group_length() {
        let elems = vec![
            (0x0000u16, 0x0100u16, encode_us(0x0030)),
            (0x0000u16, 0x0800u16, encode_us(0x0101)),
        ];
        let bytes = encode_command_dataset(&elems);
        let group = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
        let elem  = u16::from_le_bytes(bytes[2..4].try_into().unwrap());
        assert_eq!((group, elem), (0x0000, 0x0000)); // CommandGroupLength tag
        // The value encodes the byte count of all elements after the group-length element.
        let gl = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        assert_eq!(gl, bytes.len() - 12);
    }

    // ── parse_command_response ────────────────────────────────────────────────

    #[test]
    fn parse_command_response_pending_with_dataset() {
        let mut buf = Vec::new();
        // (0000,0800) CommandDataSetType = 0x0000 (dataset present)
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        buf.extend_from_slice(&0x0800u16.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        // (0000,0900) Status = 0xFF00 (PENDING)
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        buf.extend_from_slice(&0x0900u16.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&0xFF00u16.to_le_bytes());
        let (status, has_dataset) = parse_command_response(&buf).unwrap();
        assert_eq!(status, 0xFF00);
        assert!(has_dataset);
    }

    #[test]
    fn parse_command_response_success_no_dataset() {
        let mut buf = Vec::new();
        // (0000,0800) CommandDataSetType = 0x0101 (no dataset)
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        buf.extend_from_slice(&0x0800u16.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&0x0101u16.to_le_bytes());
        // (0000,0900) Status = 0x0000 (SUCCESS)
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        buf.extend_from_slice(&0x0900u16.to_le_bytes());
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        let (status, has_dataset) = parse_command_response(&buf).unwrap();
        assert_eq!(status, 0x0000);
        assert!(!has_dataset);
    }

    // ── builder round-trips ───────────────────────────────────────────────────

    #[test]
    fn build_c_get_rq_command_field() {
        let bytes = build_c_get_rq("1.2.840.10008.5.1.4.1.2.2.3", 1);
        assert_eq!(parse_command_field(&bytes).unwrap(), 0x0010); // C-GET-RQ
    }

    #[test]
    fn build_c_move_rq_command_field() {
        let bytes = build_c_move_rq("1.2.840.10008.5.1.4.1.2.2.2", "DESTAE", 2);
        assert_eq!(parse_command_field(&bytes).unwrap(), 0x0021); // C-MOVE-RQ
    }

    #[test]
    fn build_c_store_rq_round_trip() {
        let sop_class    = "1.2.840.10008.5.1.4.1.1.2";
        let sop_instance = "1.2.3.4.5.6.7";
        let bytes = build_c_store_rq(sop_class, sop_instance, 3, None);
        let (cls, inst, msg, originator) = parse_c_store_rq_command(&bytes).unwrap();
        assert_eq!(cls, sop_class);
        assert_eq!(inst, sop_instance);
        assert_eq!(msg, 3);
        assert_eq!(originator, None, "no Move Originator Message ID on a plain C-STORE-RQ");
    }

    #[test]
    fn build_c_store_rq_move_originator_tag_present() {
        let bytes = build_c_store_rq("1.2.3", "4.5.6", 4, Some(("ORIGIN_AE", 99)));
        // (0000,1030) MoveOriginatorAET in little-endian encoding
        let tag_bytes = [0x00u8, 0x00, 0x30, 0x10];
        assert!(bytes.windows(4).any(|w| w == tag_bytes));
        // (0000,1031) is what a shared C-MOVE listener routes by.
        let (.., originator) = parse_c_store_rq_command(&bytes).unwrap();
        assert_eq!(originator, Some(99));
    }

    #[test]
    fn build_c_store_rsp_command_field_is_c_store_rsp() {
        let bytes = build_c_store_rsp("1.2.3", "4.5.6", 5, 0x0000);
        // C-STORE-RSP command field per DICOM PS3.7 = 0x8001
        assert_eq!(parse_command_field(&bytes).unwrap(), 0x8001);
    }

    #[test]
    fn build_c_store_rsp_answers_with_message_id_being_responded_to() {
        let bytes = build_c_store_rsp("1.2.3", "4.5.6", 5, 0x0000);
        let cmd = crate::dimse::scp::pdu::decode_dataset(&bytes, IMPLICIT_VR_LE).unwrap();
        let responded_to = cmd.element(dicom_core::Tag(0x0000, 0x0120)).unwrap();
        assert_eq!(responded_to.to_int::<u16>().unwrap(), 5);
        assert!(cmd.element(dicom_core::Tag(0x0000, 0x0110)).is_err(), "MessageID is the request's");
    }

    #[test]
    fn parse_error_comment_reads_and_trims_the_comment() {
        let bytes = crate::dimse::build_cfind_rsp_command_with_comment("1.2.3", 1, 0xC000, false, Some("no key"));
        assert_eq!(parse_error_comment(&bytes).as_deref(), Some("no key"));
        let bytes = crate::dimse::build_cfind_rsp_command("1.2.3", 1, 0xC000, false);
        assert_eq!(parse_error_comment(&bytes), None);
    }

    // ── parse_command_field edge cases ────────────────────────────────────────

    #[test]
    fn parse_command_field_empty_returns_sentinel() {
        assert_eq!(parse_command_field(&[]).unwrap(), 0xFFFF);
    }
}
