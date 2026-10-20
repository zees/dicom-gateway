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
//! C-FIND SCU implementation (DIMSE PS3.4 C.4.1).
//!
//! The public entry point is `execute_cfind`.  Everything below it is private
//! protocol machinery.
//!
//! ## Parallelism note
//! The function is fully synchronous (blocking I/O via dicom-ul).  Callers
//! must run it inside `tokio::task::spawn_blocking`.

use std::io::{Cursor, Read, Write};

use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::{
    entries::IMPLICIT_VR_LITTLE_ENDIAN, TransferSyntaxIndex, TransferSyntaxRegistry,
};
use dicom_ul::{
    association::CloseSocket,
    pdu::{PDataValue, PDataValueType, Pdu},
    ClientAssociation,
};
use tracing::{debug, warn};

use super::{
    client::STUDY_ROOT_FIND,
    encode::{
        encode_command_dataset, encode_empty, encode_uid, encode_us, identifier_for_context,
        parse_command_response,
    },
};
use crate::error::{GatewayError, Result};

// ─── SOP-class lookup ─────────────────────────────────────────────────────────

/// Find the negotiated presentation-context ID for the Study Root C-FIND SOP
/// class.  Returns an error if the PACS rejected the context.
pub fn find_study_root_pc<S: Read + Write + CloseSocket>(assoc: &ClientAssociation<S>) -> Result<u8> {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == STUDY_ROOT_FIND)
        .map(|pc| pc.id)
        .ok_or(GatewayError::NoPresentationContext(STUDY_ROOT_FIND))
}

// ─── Command building ─────────────────────────────────────────────────────────

/// Build a C-FIND-RQ command set encoded as Implicit VR LE bytes.
fn build_cfind_rq(sop_class: &str, message_id: u16) -> Vec<u8> {
    encode_command_dataset(&[
        (0x0000, 0x0002, encode_uid(sop_class)), // AffectedSOPClassUID
        (0x0000, 0x0100, encode_us(0x0020)),     // CommandField: C-FIND-RQ
        (0x0000, 0x0110, encode_us(message_id)), // MessageID
        (0x0000, 0x0700, encode_us(0x0000)),     // Priority: medium
        (0x0000, 0x0800, encode_us(0x0000)),     // CommandDataSetType: dataset follows
    ])
}

// ─── PDU-level helpers ────────────────────────────────────────────────────────

fn collect_pdata<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>, want: PDataValueType) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let received = crate::perf::dimse::receiving(|| assoc.receive());
        match received.map_err(GatewayError::dimse)? {
            Pdu::PData { data } => {
                for item in data {
                    if item.value_type == want {
                        buf.extend_from_slice(&item.data);
                        if item.is_last {
                            return Ok(buf);
                        }
                    }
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

// ─── Dataset parsing ──────────────────────────────────────────────────────────

fn parse_identifier(data: Vec<u8>, ts_uid: &str) -> Result<InMemDicomObject> {
    let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let ts = TransferSyntaxRegistry.get(ts_uid).unwrap_or(&fallback);
    debug!(ts_uid, "Parsing identifier dataset");
    InMemDicomObject::read_dataset_with_ts(Cursor::new(data), ts)
        .map_err(|e| GatewayError::DicomParse(e.to_string()))
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// Execute a Study Root C-FIND and return all matching identifier datasets as
/// `InMemDicomObject` instances.
///
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset (it is
/// re-encoded for the accepted transfer syntax); use
/// [`crate::dicomweb::server::qido::params`] to build it from HTTP query params.
///
/// **This function blocks** — run it inside `tokio::task::spawn_blocking`.
pub fn execute_cfind<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<InMemDicomObject>> {
    let identifier_bytes = identifier_for_context(assoc, pc_id, identifier_bytes)?;
    let cmd_bytes = build_cfind_rq(STUDY_ROOT_FIND, message_id);
    debug!(pc_id, message_id, len = cmd_bytes.len(), "Sending C-FIND-RQ command");

    send(assoc, Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: cmd_bytes,
        }],
    })?;

    debug!(len = identifier_bytes.len(), "Sending C-FIND-RQ identifier");
    send(assoc, Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Data,
            is_last: true,
            data: identifier_bytes,
        }],
    })?;
    crate::perf::dimse::requested();

    let ts_uid = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == pc_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| "1.2.840.10008.1.2".to_string());
    debug!(ts_uid, "Using transfer syntax for response datasets");

    let mut results: Vec<InMemDicomObject> = Vec::new();

    loop {
        let cmd_bytes = collect_pdata(assoc, PDataValueType::Command)?;
        let (status, has_dataset) =
            parse_command_response(&cmd_bytes).map_err(|e| GatewayError::DicomParse(e.to_string()))?;

        debug!(status = format!("0x{status:04X}"), has_dataset, "C-FIND-RSP");

        if has_dataset {
            let data_bytes = collect_pdata(assoc, PDataValueType::Data)?;
            let obj = parse_identifier(data_bytes, &ts_uid)?;
            results.push(obj);
        }

        match status {
            0xFF00 | 0xFF01 => continue,
            0x0000 => break,
            0xFE00 => { debug!("C-FIND cancelled by PACS"); break; }
            _ => {
                warn!(status = format!("0x{status:04X}"), "C-FIND returned non-success status");
                return Err(GatewayError::DimseStatus(status));
            }
        }
    }

    debug!(count = results.len(), "C-FIND complete");
    Ok(results)
}

// ─── Placeholder return attributes ───────────────────────────────────────────

pub fn study_return_attrs() -> Vec<(u16, u16, Vec<u8>)> {
    vec![
        (0x0008, 0x0056, encode_empty()), // InstanceAvailability
        (0x0008, 0x0061, encode_empty()), // ModalitiesInStudy
        (0x0008, 0x1030, encode_empty()), // StudyDescription
        (0x0010, 0x0030, encode_empty()), // PatientBirthDate
        (0x0010, 0x0040, encode_empty()), // PatientSex
        (0x0010, 0x1010, encode_empty()), // PatientAge
        (0x0020, 0x1206, encode_empty()), // NumberOfStudyRelatedSeries
        (0x0020, 0x1208, encode_empty()), // NumberOfStudyRelatedInstances
    ]
}

pub fn series_return_attrs() -> Vec<(u16, u16, Vec<u8>)> {
    vec![
        (0x0008, 0x0021, encode_empty()), // SeriesDate
        (0x0008, 0x0031, encode_empty()), // SeriesTime
        (0x0008, 0x0060, encode_empty()), // Modality
        (0x0008, 0x103E, encode_empty()), // SeriesDescription
        (0x0020, 0x0011, encode_empty()), // SeriesNumber
        (0x0020, 0x1209, encode_empty()), // NumberOfSeriesRelatedInstances
    ]
}

pub fn instance_return_attrs() -> Vec<(u16, u16, Vec<u8>)> {
    vec![
        (0x0008, 0x0016, encode_empty()), // SOPClassUID
        (0x0020, 0x0013, encode_empty()), // InstanceNumber
        (0x0028, 0x0008, encode_empty()), // NumberOfFrames
        (0x0028, 0x0010, encode_empty()), // Rows
        (0x0028, 0x0011, encode_empty()), // Columns
        (0x0028, 0x0100, encode_empty()), // BitsAllocated
    ]
}
