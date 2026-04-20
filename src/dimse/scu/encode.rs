//! Low-level DICOM binary helpers: Implicit VR Little Endian encoding for
//! DIMSE command sets and identifier datasets, plus response command parsing.
//!
//! We encode manually here rather than going through dicom-object so that the
//! command and identifier bytes are produced with zero ambiguity and no
//! dependency on higher-level serialisation APIs.

use std::io::{Cursor, Read};

// ─── Encoding ────────────────────────────────────────────────────────────────

/// Encode a single DICOM data element in Implicit VR LE.
///
/// The value is zero-padded to an even byte count as required by the standard
/// (strictly the padding byte should be 0x20 for string VRs and 0x00 for
/// binary/UI VRs, but 0x00 is always accepted by real-world PACS).
pub fn encode_element(group: u16, elem: u16, value: &[u8]) -> Vec<u8> {
    let mut padded = value.to_vec();
    if padded.len() % 2 != 0 {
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
    sorted.iter()
        .flat_map(|(g, e, v)| encode_element(*g, *e, v))
        .collect()
}

// ─── Value helpers ────────────────────────────────────────────────────────────

/// Encode a string VR (CS, LO, SH, PN, …). Space-padded to even length.
pub fn encode_str(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    if bytes.len() % 2 != 0 {
        bytes.push(b' ');
    }
    bytes
}

/// Encode a UI VR (UID). Null-padded to even length per PS3.5 §6.2.
pub fn encode_uid(s: &str) -> Vec<u8> {
    let mut bytes = s.as_bytes().to_vec();
    if bytes.len() % 2 != 0 {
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
        (0x0000, 0x0100, encode_us(0x8120)),         // CommandField: C-STORE-RSP
        (0x0000, 0x0110, encode_us(message_id)),     // MessageIDBeingRespondedTo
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
pub fn parse_c_store_rq_command(cmd_bytes: &[u8]) -> std::io::Result<(String, String, u16)> {
    let mut cursor = Cursor::new(cmd_bytes);
    let mut sop_class    = String::new();
    let mut sop_instance = String::new();
    let mut message_id   = 0u16;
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
            (0x0000, 0x1000) => {
                sop_instance = String::from_utf8_lossy(&value)
                    .trim_end_matches('\0').trim().to_string();
            }
            _ => {}
        }
    }
    Ok((sop_class, sop_instance, message_id))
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
