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
//! DIMSE protocol helpers (constants, command parsing and building) and sub-modules.
//!
//! DIMSE command sets (group 0000) are always encoded with Implicit VR Little
//! Endian, regardless of the negotiated transfer syntax.  This module handles
//! parsing and building those command sets purely through raw byte manipulation
//! so we do not depend on dicom-object for the command layer.

pub mod auth;
pub mod scp;
pub mod scu;

use anyhow::{anyhow, Result};

/// Send every PDU as soon as it is written.
///
/// DIMSE often writes several small PDUs in a row without waiting for an
/// answer: a pending C-GET-RSP followed by the next C-STORE-RQ, or the last
/// pending response followed by the final one. With Nagle's algorithm on, the
/// second write waits for the peer's delayed ACK — about 40 ms on Linux,
/// up to 200 ms on Windows — once per association, or once per instance on a
/// series C-GET. Call on every DIMSE socket, before any TLS wrapping.
pub(crate) fn disable_nagle(stream: &std::net::TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        tracing::warn!(error = %e, "Could not disable Nagle's algorithm on a DIMSE socket");
    }
}

// ── Command field values ──────────────────────────────────────────────────────

pub const C_FIND_RQ: u16 = 0x0020;
pub const C_FIND_RSP: u16 = 0x8020;
pub const C_GET_RQ: u16 = 0x0010;
pub const C_GET_RSP: u16 = 0x8010;
pub const C_MOVE_RQ: u16 = 0x0021;
pub const C_MOVE_RSP: u16 = 0x8021;
pub const C_STORE_RQ: u16 = 0x0001;
pub const C_STORE_RSP: u16 = 0x8001;
pub const C_ECHO_RQ: u16 = 0x0030;
pub const C_ECHO_RSP: u16 = 0x8030;
pub const C_CANCEL_RQ: u16 = 0x0FFF;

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
/// Failure – processing failure (generic).
pub const STATUS_FAILURE: u16 = 0x0110;
/// Warning – sub-operations complete, one or more failures or warnings.
pub const STATUS_WARNING_SUBOP_INCOMPLETE: u16 = 0xB000;
/// Failure – SOP Class not supported.
pub const STATUS_SOP_CLASS_NOT_SUPPORTED: u16 = 0x0122;
/// C-MOVE failure – Move Destination unknown.
pub const STATUS_MOVE_DESTINATION_UNKNOWN: u16 = 0xA801;

// ── Dataset type flags ────────────────────────────────────────────────────────

/// CommandDataSetType when no dataset follows.
pub const DATASET_NONE: u16 = 0x0101;
/// CommandDataSetType when a dataset follows.
pub const DATASET_PRESENT: u16 = 0x0000;

// ── SOP class UIDs for C-FIND ─────────────────────────────────────────────────

pub const VERIFICATION_SOP_CLASS: &str = "1.2.840.10008.1.1";
pub const STUDY_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.2.1";
pub const PATIENT_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.1.1";
pub const STUDY_ROOT_GET: &str = "1.2.840.10008.5.1.4.1.2.2.3";
pub const PATIENT_ROOT_GET: &str = "1.2.840.10008.5.1.4.1.2.1.3";
pub const STUDY_ROOT_MOVE: &str = "1.2.840.10008.5.1.4.1.2.2.2";
pub const PATIENT_ROOT_MOVE: &str = "1.2.840.10008.5.1.4.1.2.1.2";

/// Whether `uid` is one of the Query/Retrieve information models the SCP
/// implements. Anything else (Modality Worklist, Composite Instance Root, …)
/// gets `STATUS_SOP_CLASS_NOT_SUPPORTED` rather than a study-level answer.
pub fn is_supported_qr_model(uid: &str) -> bool {
    matches!(
        uid,
        STUDY_ROOT_FIND | PATIENT_ROOT_FIND | STUDY_ROOT_GET
            | PATIENT_ROOT_GET | STUDY_ROOT_MOVE | PATIENT_ROOT_MOVE
    )
}

/// Common DICOM storage SOP class UIDs, registered to accept C-STORE sub-ops in C-GET.
pub const STORAGE_SOP_CLASSES: &[&str] = &[
    "1.2.840.10008.5.1.4.1.1.1",       // Computed Radiography Image Storage
    "1.2.840.10008.5.1.4.1.1.1.1",     // Digital X-Ray Image Storage – For Presentation
    "1.2.840.10008.5.1.4.1.1.1.2",     // Digital Mammography X-Ray Image Storage – For Presentation
    "1.2.840.10008.5.1.4.1.1.2",       // CT Image Storage
    "1.2.840.10008.5.1.4.1.1.2.1",     // Enhanced CT Image Storage
    "1.2.840.10008.5.1.4.1.1.30",      // ParametricMapStorage
    "1.2.840.10008.5.1.4.1.1.3.1",     // Ultrasound Multi-frame Image Storage
    "1.2.840.10008.5.1.4.1.1.4",       // MR Image Storage
    "1.2.840.10008.5.1.4.1.1.4.1",     // Enhanced MR Image Storage
    "1.2.840.10008.5.1.4.1.1.4.2",     // MR Spectroscopy Storage
    "1.2.840.10008.5.1.4.1.1.6.1",     // Ultrasound Image Storage
    "1.2.840.10008.5.1.4.1.1.7",       // Secondary Capture Image Storage
    "1.2.840.10008.5.1.4.1.1.66",      // RawDataStorage
    "1.2.840.10008.5.1.4.1.1.7.1",     // Multi-frame Single Bit SC Image Storage
    "1.2.840.10008.5.1.4.1.1.7.2",     // Multi-frame Grayscale Byte SC Image Storage
    "1.2.840.10008.5.1.4.1.1.7.3",     // Multi-frame Grayscale Word SC Image Storage
    "1.2.840.10008.5.1.4.1.1.7.4",     // Multi-frame True Color SC Image Storage
    "1.2.840.10008.5.1.4.1.1.11.1",    // Grayscale Softcopy Presentation State Storage
    "1.2.840.10008.5.1.4.1.1.12.1",    // X-Ray Angiographic Image Storage
    "1.2.840.10008.5.1.4.1.1.12.1.1",  // Enhanced XA Image Storage
    "1.2.840.10008.5.1.4.1.1.12.2",    // X-Ray RF Image Storage
    "1.2.840.10008.5.1.4.1.1.20",      // Nuclear Medicine Image Storage
    "1.2.840.10008.5.1.4.1.1.66.1",    // SpatialRegistrationStorage
    "1.2.840.10008.5.1.4.1.1.66.2",    // SpatialFiducialsStorage
    "1.2.840.10008.5.1.4.1.1.66.3",    // DeformableSpatialRegistrationStorage
    "1.2.840.10008.5.1.4.1.1.66.4",    // Segmentation Storage
    "1.2.840.10008.5.1.4.1.1.66.5",    // Surface Segmentation Storage
    "1.2.840.10008.5.1.4.1.1.66.6",    // TractographyResultsStorage
    "1.2.840.10008.5.1.4.1.1.68.1",    // SurfaceScanMeshStorage
    "1.2.840.10008.5.1.4.1.1.68.2",    // SurfaceScanPointCloudStorage
    "1.2.840.10008.5.1.4.1.1.77.1.5.3",  // StereometricRelationshipStorage
    "1.2.840.10008.5.1.4.1.1.88.11",   // Basic Text SR Storage
    "1.2.840.10008.5.1.4.1.1.88.33",   // Comprehensive SR Storage
    "1.2.840.10008.5.1.4.1.1.88.67",   // X-Ray Radiation Dose SR Storage
    "1.2.840.10008.5.1.4.1.1.88.73",   // PatientRadiationDoseSRStorage
    "1.2.840.10008.5.1.4.1.1.88.76",   // EnhancedXRayRadiationDoseSRStorage
    "1.2.840.10008.5.1.4.1.1.88.59",   // KeyObjectSelectionSRStorage
    "1.2.840.10008.5.1.4.1.1.104.1",   // Encapsulated PDF Storage
    "1.2.840.10008.5.1.4.1.1.128",     // Positron Emission Tomography Image Storage
    "1.2.840.10008.5.1.4.1.1.130",     // Enhanced PET Image Storage
    "1.2.840.10008.5.1.4.1.1.481.1",   // RT Image Storage
    "1.2.840.10008.5.1.4.1.1.481.2",   // RT Dose Storage
    "1.2.840.10008.5.1.4.1.1.481.3",   // RT Structure Set Storage
    "1.2.840.10008.5.1.4.1.1.481.4",   // RTBeamsTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.5",   // RT Plan Storage
    "1.2.840.10008.5.1.4.1.1.481.6",   // RTBrachyTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.7",   // RTTreatmentSummaryRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.8",   // RTIonPlanStorage
    "1.2.840.10008.5.1.4.1.1.481.9",   // RTIonBeamsTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.10",  // RTPhysicianIntentStorage
    "1.2.840.10008.5.1.4.1.1.481.11",  // RTSegmentAnnotationStorage
    "1.2.840.10008.5.1.4.1.1.481.12",  // RTRadiationSetStorage
    "1.2.840.10008.5.1.4.1.1.481.13",  // CArmPhotonElectronRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.14",  // TomotherapeuticRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.15",  // RoboticArmRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.18",  // TomotherapeuticRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.19",  // CArmPhotonElectronRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.20",  // RoboticArmRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.21",  // RTRadiationSetDeliveryInstructionStorage
    "1.2.840.10008.5.1.4.1.1.481.22",  // RTTreatmentPreparationStorage
    "1.2.840.10008.5.1.4.1.1.481.23",  // EnhancedRTImageStorage
    "1.2.840.10008.5.1.4.1.1.481.24",  // EnhancedContinuousRTImageStorage
    "1.2.840.10008.5.1.4.1.1.481.25",  // RTPatientPositionAcquisitionInstructionStorage
    "1.2.840.10008.5.1.4.34.7",        // RTBeamsDeliveryInstructionStorage
    "1.2.840.10008.5.1.4.34.10",       // RTBrachyApplicationSetupDeliveryInstructionsStorage
];

/// RT storage SOP classes — all share a tendency toward large attribute values
/// (DVH Data, pixel data grids) that exceed the Explicit VR 16-bit length limit.
pub const RT_SOP_CLASSES: &[&str] = &[
    "1.2.840.10008.5.1.4.1.1.481.1",   // RT Image Storage
    "1.2.840.10008.5.1.4.1.1.481.2",   // RT Dose Storage
    "1.2.840.10008.5.1.4.1.1.481.3",   // RT Structure Set Storage
    "1.2.840.10008.5.1.4.1.1.481.4",   // RTBeamsTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.5",   // RT Plan Storage
    "1.2.840.10008.5.1.4.1.1.481.6",   // RTBrachyTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.7",   // RTTreatmentSummaryRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.8",   // RTIonPlanStorage
    "1.2.840.10008.5.1.4.1.1.481.9",   // RTIonBeamsTreatmentRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.10",  // RTPhysicianIntentStorage
    "1.2.840.10008.5.1.4.1.1.481.11",  // RTSegmentAnnotationStorage
    "1.2.840.10008.5.1.4.1.1.481.12",  // RTRadiationSetStorage
    "1.2.840.10008.5.1.4.1.1.481.13",  // CArmPhotonElectronRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.14",  // TomotherapeuticRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.15",  // RoboticArmRadiationStorage
    "1.2.840.10008.5.1.4.1.1.481.18",  // TomotherapeuticRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.19",  // CArmPhotonElectronRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.20",  // RoboticArmRadiationRecordStorage
    "1.2.840.10008.5.1.4.1.1.481.21",  // RTRadiationSetDeliveryInstructionStorage
    "1.2.840.10008.5.1.4.1.1.481.22",  // RTTreatmentPreparationStorage
    "1.2.840.10008.5.1.4.1.1.481.23",  // EnhancedRTImageStorage
    "1.2.840.10008.5.1.4.1.1.481.24",  // EnhancedContinuousRTImageStorage
    "1.2.840.10008.5.1.4.1.1.481.25",  // RTPatientPositionAcquisitionInstructionStorage
    "1.2.840.10008.5.1.4.34.7",        // RTBeamsDeliveryInstructionStorage
    "1.2.840.10008.5.1.4.34.10",       // RTBrachyApplicationSetupDeliveryInstructionsStorage
];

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
    pub affected_sop_instance: String,
    /// MoveDestination (0000,0600) — present in C-MOVE-RQ.
    pub move_destination: String,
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
                (0x0000, 0x0700) if len >= 2 => {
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
                (0x0000, 0x1000) => {
                    cmd.affected_sop_instance = decode_ui(value);
                }
                // MoveDestination
                (0x0000, 0x0600) => {
                    cmd.move_destination = std::str::from_utf8(value)
                        .unwrap_or("")
                        .trim_end_matches('\0')
                        .trim()
                        .to_string();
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
    build_cfind_rsp_command_with_comment(sop_class, msg_id, status, has_dataset, None)
}

/// [`build_cfind_rsp_command`] with an Error Comment `(0000,0902)`, which
/// tells the SCU why a query failed. LO: cut to 64 characters.
pub fn build_cfind_rsp_command_with_comment(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    has_dataset: bool,
    comment: Option<&str>,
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
    if let Some(comment) = comment {
        tail.extend(encode_lo_elem(0x0000, 0x0902, comment)); // ErrorComment
    }

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32); // CommandGroupLength
    buf.extend(tail);
    buf
}

/// Encode an LO element: at most 64 characters, ASCII (the command set has
/// no character set), space-padded to even length.
fn encode_lo_elem(group: u16, element: u16, value: &str) -> Vec<u8> {
    let mut bytes: Vec<u8> = value
        .chars()
        .map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '\\' { c as u8 } else { b'?' })
        .take(64)
        .collect();
    if !bytes.len().is_multiple_of(2) {
        bytes.push(b' ');
    }
    let mut buf = Vec::with_capacity(8 + bytes.len());
    buf.extend_from_slice(&encode_tag(group, element));
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&bytes);
    buf
}

/// Build a C-GET-RSP command set.
pub fn build_cget_rsp_command(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    remaining: u16,
    completed: u16,
    failed: u16,
    warning: u16,
) -> Vec<u8> {
    build_cget_rsp_command_with(sop_class, msg_id, status, [remaining, completed, failed, warning], false, None)
}

/// [`build_cget_rsp_command`] with what a final response may add: an Error
/// Comment `(0000,0902)` saying why the C-GET failed (LO: cut to 64
/// characters), and `has_identifier` announcing the identifier with the Failed
/// SOP Instance UID List that follows. `counts` are remaining, completed,
/// failed and warning sub-operations.
pub fn build_cget_rsp_command_with(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    counts: [u16; 4],
    has_identifier: bool,
    comment: Option<&str>,
) -> Vec<u8> {
    let [remaining, completed, failed, warning] = counts;
    let dataset_type = if has_identifier { DATASET_PRESENT } else { DATASET_NONE };
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class));     // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_GET_RSP));     // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0120, msg_id));        // MessageIDBeingRespondedTo
    tail.extend(encode_us_elem(0x0000, 0x0800, dataset_type));  // CommandDataSetType
    tail.extend(encode_us_elem(0x0000, 0x0900, status));        // Status
    if let Some(comment) = comment {
        tail.extend(encode_lo_elem(0x0000, 0x0902, comment));   // ErrorComment
    }
    tail.extend(encode_us_elem(0x0000, 0x1020, remaining));     // NumberOfRemainingSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1021, completed));     // NumberOfCompletedSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1022, failed));        // NumberOfFailedSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1023, warning));       // NumberOfWarningSuboperations

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

#[cfg(test)]
mod cget_rsp_tests {
    use super::*;

    /// Every multi-frame Secondary Capture class is negotiable — a missing
    /// one was refused at association time and its instances could not be
    /// retrieved — and no class is listed twice, which would propose it twice.
    #[test]
    fn the_storage_classes_hold_every_multi_frame_sc_class_once() {
        for n in 1..=4 {
            let uid = format!("1.2.840.10008.5.1.4.1.1.7.{n}");
            assert!(STORAGE_SOP_CLASSES.contains(&uid.as_str()), "{uid} missing");
        }
        let mut seen = std::collections::HashSet::new();
        for uid in STORAGE_SOP_CLASSES {
            assert!(seen.insert(uid), "{uid} listed twice");
        }
    }

    #[test]
    fn a_final_c_get_rsp_carries_its_comment_and_announces_its_identifier() {
        let plain = DimseCommand::parse(&build_cget_rsp_command("1.2", 7, 0xC000, 0, 0, 1, 0)).unwrap();
        assert_eq!(plain.dataset_type, DATASET_NONE);

        let bytes = build_cget_rsp_command_with("1.2", 7, 0xC000, [0, 0, 1, 0], true, Some("why"));
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!((cmd.status, cmd.message_id_resp, cmd.dataset_type), (0xC000, 7, DATASET_PRESENT));
        assert!(bytes.windows(4).any(|w| w == b"why "), "Error Comment, padded to even length");
    }
}

/// Build a C-MOVE-RSP command set.
pub fn build_cmove_rsp_command(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    remaining: u16,
    completed: u16,
    failed: u16,
    warning: u16,
) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class));     // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_MOVE_RSP));    // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0120, msg_id));        // MessageIDBeingRespondedTo
    tail.extend(encode_us_elem(0x0000, 0x0800, DATASET_NONE));  // CommandDataSetType
    tail.extend(encode_us_elem(0x0000, 0x0900, status));        // Status
    tail.extend(encode_us_elem(0x0000, 0x1020, remaining));     // NumberOfRemainingSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1021, completed));     // NumberOfCompletedSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1022, failed));        // NumberOfFailedSuboperations
    tail.extend(encode_us_elem(0x0000, 0x1023, warning));       // NumberOfWarningSuboperations

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

/// Build a C-ECHO-RSP command set.
pub fn build_cecho_rsp_command(sop_class: &str, msg_id: u16, status: u16) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class)); // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_ECHO_RSP)); // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0120, msg_id));     // MessageIDBeingRespondedTo
    tail.extend(encode_us_elem(0x0000, 0x0800, DATASET_NONE)); // CommandDataSetType
    tail.extend(encode_us_elem(0x0000, 0x0900, status));     // Status

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

/// Build a C-ECHO-RQ command set.
pub fn build_cecho_rq_command(sop_class: &str, msg_id: u16) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class)); // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_ECHO_RQ)); // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0110, msg_id)); // MessageID
    tail.extend(encode_us_elem(0x0000, 0x0800, DATASET_NONE)); // CommandDataSetType

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

/// Build a C-STORE-RSP command set.
pub fn build_cstore_rsp_command(
    sop_class: &str,
    msg_id: u16,
    status: u16,
    sop_instance: &str,
) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class));
    tail.extend(encode_us_elem(0x0000, 0x0100, C_STORE_RSP));
    tail.extend(encode_us_elem(0x0000, 0x0120, msg_id));
    tail.extend(encode_us_elem(0x0000, 0x0800, DATASET_NONE));
    tail.extend(encode_us_elem(0x0000, 0x0900, status));
    tail.extend(encode_ui_elem(0x0000, 0x1000, sop_instance));

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
    buf.extend(tail);
    buf
}

/// Build a C-STORE-RQ command set.
pub fn build_cstore_rq_command(sop_class: &str, msg_id: u16, sop_instance: &str) -> Vec<u8> {
    let mut tail: Vec<u8> = Vec::new();
    tail.extend(encode_ui_elem(0x0000, 0x0002, sop_class));       // AffectedSOPClassUID
    tail.extend(encode_us_elem(0x0000, 0x0100, C_STORE_RQ));      // CommandField
    tail.extend(encode_us_elem(0x0000, 0x0110, msg_id));          // MessageID
    tail.extend(encode_us_elem(0x0000, 0x0700, 0x0000));          // Priority (medium)
    tail.extend(encode_us_elem(0x0000, 0x0800, DATASET_PRESENT)); // CommandDataSetType
    tail.extend(encode_ui_elem(0x0000, 0x1000, sop_instance));    // AffectedSOPInstanceUID

    let mut buf = encode_ul_elem(0x0000, 0x0000, tail.len() as u32);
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
    if !bytes.len().is_multiple_of(2) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfind_rsp_round_trip() {
        let bytes = build_cfind_rsp_command(STUDY_ROOT_FIND, 1, STATUS_SUCCESS, false);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_FIND_RSP);
        assert_eq!(cmd.affected_sop_class, STUDY_ROOT_FIND);
        assert_eq!(cmd.message_id_resp, 1);
        assert_eq!(cmd.status, STATUS_SUCCESS);
        assert!(!cmd.has_dataset());
    }

    #[test]
    fn cfind_rsp_carries_an_error_comment() {
        let bytes = build_cfind_rsp_command_with_comment(
            STUDY_ROOT_FIND, 3, STATUS_FAILURE_CANNOT_UNDERSTAND, false,
            Some("(300C,0060) needs SeriesInstanceUID or SOPInstanceUID in the query"),
        );
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.status, STATUS_FAILURE_CANNOT_UNDERSTAND);
        let group_length = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        assert_eq!(group_length, bytes.len() - 12);
        let comment = [0x00, 0x00, 0x02, 0x09];
        let at = bytes.windows(4).position(|w| w == comment).expect("Error Comment present");
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        assert!(len <= 64 && len.is_multiple_of(2));
        assert!(bytes[at + 8..].starts_with(b"(300C,0060) needs"));
    }

    #[test]
    fn dimse_sockets_send_without_nagle_delay() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        assert!(!accepted.nodelay().unwrap(), "Nagle is on by default");

        disable_nagle(&accepted);
        disable_nagle(&client);
        assert!(accepted.nodelay().unwrap());
        assert!(client.nodelay().unwrap());
    }

    #[test]
    fn cfind_rsp_pending_with_dataset() {
        let bytes = build_cfind_rsp_command(STUDY_ROOT_FIND, 2, STATUS_PENDING, true);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.status, STATUS_PENDING);
        assert!(cmd.has_dataset());
    }

    #[test]
    fn cget_rsp_round_trip() {
        let bytes = build_cget_rsp_command(STUDY_ROOT_GET, 3, STATUS_SUCCESS, 0, 2, 0, 0);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_GET_RSP);
        assert_eq!(cmd.status, STATUS_SUCCESS);
        assert!(!cmd.has_dataset());
    }

    #[test]
    fn cmove_rsp_round_trip() {
        let bytes = build_cmove_rsp_command(STUDY_ROOT_MOVE, 4, STATUS_SUCCESS, 0, 1, 0, 0);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_MOVE_RSP);
        assert_eq!(cmd.status, STATUS_SUCCESS);
    }

    #[test]
    fn cecho_rsp_round_trip() {
        let bytes = build_cecho_rsp_command(VERIFICATION_SOP_CLASS, 5, STATUS_SUCCESS);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_ECHO_RSP);
        assert_eq!(cmd.affected_sop_class, VERIFICATION_SOP_CLASS);
        assert_eq!(cmd.message_id_resp, 5);
        assert_eq!(cmd.status, STATUS_SUCCESS);
    }

    #[test]
    fn cecho_rq_round_trip() {
        let bytes = build_cecho_rq_command(VERIFICATION_SOP_CLASS, 6);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_ECHO_RQ);
        assert_eq!(cmd.message_id, 6);
        assert!(!cmd.has_dataset());
    }

    #[test]
    fn cstore_rsp_round_trip() {
        let sop_instance = "1.2.3.4.5";
        let bytes = build_cstore_rsp_command(STORAGE_SOP_CLASSES[1], 7, STATUS_SUCCESS, sop_instance);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_STORE_RSP);
        assert_eq!(cmd.status, STATUS_SUCCESS);
        assert_eq!(cmd.affected_sop_instance, sop_instance);
        assert_eq!(cmd.message_id_resp, 7);
    }

    #[test]
    fn cstore_rq_round_trip() {
        let sop_instance = "1.2.3.4.5";
        let bytes = build_cstore_rq_command(STORAGE_SOP_CLASSES[0], 8, sop_instance);
        let cmd = DimseCommand::parse(&bytes).unwrap();
        assert_eq!(cmd.command_field, C_STORE_RQ);
        assert_eq!(cmd.message_id, 8);
        assert_eq!(cmd.affected_sop_instance, sop_instance);
        assert!(cmd.has_dataset());
    }

    #[test]
    fn parse_move_destination_trimmed() {
        let mut buf = Vec::new();
        let dest = b"ARCHIVE "; // space-padded AE title
        buf.extend_from_slice(&0x0000u16.to_le_bytes());
        buf.extend_from_slice(&0x0600u16.to_le_bytes());
        buf.extend_from_slice(&(dest.len() as u32).to_le_bytes());
        buf.extend_from_slice(dest);
        let cmd = DimseCommand::parse(&buf).unwrap();
        assert_eq!(cmd.move_destination, "ARCHIVE");
    }

    #[test]
    fn parse_element_beyond_buffer_returns_error() {
        // Header claims length=100 but only 8 bytes in buffer.
        let mut buf = vec![0u8; 8];
        buf[4] = 100; // length field (low byte)
        assert!(DimseCommand::parse(&buf).is_err());
    }

    #[test]
    fn parse_empty_returns_defaults() {
        let cmd = DimseCommand::parse(&[]).unwrap();
        assert_eq!(cmd.command_field, 0);
        assert!(!cmd.has_dataset());
    }
}
