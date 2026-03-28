//! DIMSE protocol helpers.
//!
//! DIMSE command sets (group 0000) are always encoded with Implicit VR Little
//! Endian, regardless of the negotiated transfer syntax.  This module handles
//! parsing and building those command sets purely through raw byte manipulation
//! so we do not depend on dicom-object for the command layer.

use anyhow::{anyhow, Result};

// ── Command field values ──────────────────────────────────────────────────────

pub const C_FIND_RQ: u16 = 0x0020;
pub const C_FIND_RSP: u16 = 0x8020;

// ── Status codes ──────────────────────────────────────────────────────────────

/// Pending – more matches to come.
pub const STATUS_PENDING: u16 = 0xFF00;
/// Success – all matches returned.
pub const STATUS_SUCCESS: u16 = 0x0000;
/// Failure – refused: out of resources.
#[allow(dead_code)]
pub const STATUS_REFUSED_OOR: u16 = 0xA700;
/// Failure – identifier does not match SOP class.
#[allow(dead_code)]
pub const STATUS_ID_NO_MATCH: u16 = 0xA900;
/// Failure – unable to process (generic).
pub const STATUS_FAILURE_CANNOT_UNDERSTAND: u16 = 0xC000;

// ── Dataset type flags ────────────────────────────────────────────────────────

/// CommandDataSetType when no dataset follows.
pub const DATASET_NONE: u16 = 0x0101;
/// CommandDataSetType when a dataset follows.
pub const DATASET_PRESENT: u16 = 0x0000;

// ── SOP class UIDs for C-FIND ─────────────────────────────────────────────────

pub const STUDY_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.2.1";
pub const PATIENT_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.1.1";

// ── Transfer syntax UIDs ──────────────────────────────────────────────────────

pub const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";
pub const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

// ── Command set parsing ───────────────────────────────────────────────────────

/// A parsed DIMSE command set (group-0000 elements).
#[derive(Debug, Default)]
pub struct DimseCommand {
    pub command_field: u16,
    pub affected_sop_class: String,
    pub message_id: u16,
    pub message_id_resp: u16,
    pub priority: u16,
    pub dataset_type: u16,
    pub status: u16,
}

impl DimseCommand {
    /// Parse a DIMSE command set from raw Implicit VR LE bytes.
    pub fn parse(data: &[u8]) -> Result<Self> {
        let mut cmd = DimseCommand {
            dataset_type: DATASET_NONE,
            priority: 2,
            ..Default::default()
        };

        let mut pos = 0;
        while pos + 8 <= data.len() {
            let group = u16::from_le_bytes([data[pos], data[pos + 1]]);
            let element = u16::from_le_bytes([data[pos + 2], data[pos + 3]]);
            let len =
                u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                    as usize;
            pos += 8;

            if pos + len > data.len() {
                return Err(anyhow!(
                    "Malformed DIMSE command set: element ({:04X},{:04X}) extends beyond buffer",
                    group,
                    element
                ));
            }

            let value = &data[pos..pos + len];

            match (group, element) {
                // AffectedSOPClassUID
                (0x0000, 0x0002) => {
                    cmd.affected_sop_class = decode_ui(value);
                }
                // CommandField
                (0x0000, 0x0100) if len >= 2 => {
                    cmd.command_field = u16::from_le_bytes([value[0], value[1]]);
                }
                // MessageID
                (0x0000, 0x0110) if len >= 2 => {
                    cmd.message_id = u16::from_le_bytes([value[0], value[1]]);
                }
                // MessageIDBeingRespondedTo
                (0x0000, 0x0120) if len >= 2 => {
                    cmd.message_id_resp = u16::from_le_bytes([value[0], value[1]]);
                }
                // Priority
                (0x0000, 0x0600) if len >= 2 => {
                    cmd.priority = u16::from_le_bytes([value[0], value[1]]);
                }
                // CommandDataSetType
                (0x0000, 0x0800) if len >= 2 => {
                    cmd.dataset_type = u16::from_le_bytes([value[0], value[1]]);
                }
                // Status
                (0x0000, 0x0900) if len >= 2 => {
                    cmd.status = u16::from_le_bytes([value[0], value[1]]);
                }
                _ => {}
            }

            pos += len;
        }

        Ok(cmd)
    }

    /// `true` when a dataset PDV follows the command PDV.
    pub fn has_dataset(&self) -> bool {
        self.dataset_type != DATASET_NONE
    }
}

// ── Command set building ──────────────────────────────────────────────────────

/// Build a C-FIND-RSP command set encoded as Implicit VR Little Endian bytes.
pub fn build_cfind_rsp_command(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    has_dataset: bool,
) -> Vec<u8> {
    let dataset_type: u16 = if has_dataset {
        DATASET_PRESENT
    } else {
        DATASET_NONE
    };

    // Build all elements *after* CommandGroupLength so we can compute its value.
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class)); // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_FIND_RSP)); // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0120, msg_id)); // MessageIDBeingRespondedTo
    tail.extend(encode_us_elem(0x0000, 0x0800, dataset_type)); // CommandDataSetType
    tail.extend(encode_us_elem(0x0000, 0x0900, status)); // Status

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32); // CommandGroupLength
    buf.extend(tail);
    buf
}

// ── Low-level Implicit VR LE encode helpers ───────────────────────────────────

/// Encode a US (Unsigned Short) element.
fn encode_us_elem(group: u16, element: u16, value: u16) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10);
    buf.extend_from_slice(&encode_tag(group, element));
    buf.extend_from_slice(&2u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

/// Encode a UL (Unsigned Long) element.
fn encode_ul_elem(group: u16, element: u16, value: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(12);
    buf.extend_from_slice(&encode_tag(group, element));
    buf.extend_from_slice(&4u32.to_le_bytes());
    buf.extend_from_slice(&value.to_le_bytes());
    buf
}

/// Encode a UI element (null-padded to even length).
fn encode_ui_elem(group: u16, element: u16, value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    if bytes.len() % 2 != 0 {
        bytes.push(0x00); // null padding for UI
    }
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.extend_from_slice(&encode_tag(group, element));
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&bytes);
    buf
}

fn encode_tag(group: u16, element: u16) -> [u8; 4] {
    let g = group.to_le_bytes();
    let e = element.to_le_bytes();
    [g[0], g[1], e[0], e[1]]
}

/// Decode a UID value (trim trailing null and whitespace).
fn decode_ui(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes)
        .unwrap_or("")
        .trim_end_matches('\0')
        .trim()
        .to_string()
}
