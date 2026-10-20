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

pub use super::encode::Identifier;
use super::{
    cget::{collect_pdata, send_request},
    client::STUDY_ROOT_FIND,
    encode::{
        build_c_cancel_rq, encode_command_dataset, encode_empty, encode_for_context, encode_uid,
        encode_us, parse_command_response, parse_error_comment,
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

/// How a C-FIND exchange went, beyond its results: what a caller that may
/// reuse the association needs to know.
#[derive(Debug, Default, Clone, Copy)]
pub struct FindExchange {
    /// The PACS sent at least one response. A request on a reused association
    /// that failed before any response may have met one the PACS had already
    /// closed, and is safe to send again on a fresh one.
    pub answered: bool,
    /// A C-CANCEL went out and the PACS did not confirm it with a Cancel
    /// status: it may still be on its way, or acted on, after the final
    /// response.
    pub cancel_unconfirmed: bool,
}

/// Execute a Study Root C-FIND and return all matching identifier datasets as
/// `InMemDicomObject` instances.
///
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset (it is
/// re-encoded for the accepted transfer syntax).
///
/// **This function blocks** — run it inside `tokio::task::spawn_blocking`.
pub fn execute_cfind<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
) -> Result<Vec<InMemDicomObject>> {
    let identifier = Identifier::Implicit(identifier_bytes);
    execute_cfind_with(assoc, pc_id, message_id, identifier, None, &mut FindExchange::default())
}

/// Execute a Study Root C-FIND, keeping at most `max_results` results.
///
/// The identifier is encoded once, in the transfer syntax the PACS accepted
/// on `pc_id`, and goes out in the same P-DATA-TF as the command. Once
/// `max_results` results are in and the PACS says more are pending, a
/// C-CANCEL-RQ asks it to stop. The responses are still read up to the final
/// one — a PACS that ignores the cancel sends everything — but what arrives
/// after the cancel is discarded undecoded.
///
/// **This function blocks** — run it inside `tokio::task::spawn_blocking`.
pub fn execute_cfind_with<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier: Identifier<'_>,
    max_results: Option<usize>,
    exchange: &mut FindExchange,
) -> Result<Vec<InMemDicomObject>> {
    let identifier_bytes = encode_for_context(assoc, pc_id, identifier)?;
    debug!(message_id, "C-FIND-RQ");
    send_request(assoc, pc_id, build_cfind_rq(STUDY_ROOT_FIND, message_id), identifier_bytes)?;
    crate::perf::dimse::requested();

    let ts_uid = assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == pc_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| "1.2.840.10008.1.2".to_string());
    debug!(ts_uid, "Using transfer syntax for response datasets");

    let mut results: Vec<InMemDicomObject> = Vec::new();
    // A PACS may pack a response's command and identifier into one P-DATA-TF.
    let mut spillover: Vec<PDataValue> = Vec::new();
    let mut cancelled = false;
    let mut discarded = 0usize;

    loop {
        let (_, cmd_bytes) = collect_pdata(assoc, PDataValueType::Command, &mut spillover)?;
        exchange.answered = true;
        let (status, has_dataset) =
            parse_command_response(&cmd_bytes).map_err(|e| GatewayError::DicomParse(e.to_string()))?;

        debug!(status = format!("0x{status:04X}"), has_dataset, "C-FIND-RSP");

        if has_dataset {
            let (_, data_bytes) = collect_pdata(assoc, PDataValueType::Data, &mut spillover)?;
            if cancelled {
                discarded += 1;
            } else {
                results.push(parse_identifier(data_bytes, &ts_uid)?);
            }
        }

        match status {
            0xFF00 | 0xFF01 => {
                if !cancelled && max_results.is_some_and(|max| results.len() >= max) {
                    debug!(results = results.len(), "C-FIND has its page; sending C-CANCEL-RQ");
                    send(assoc, Pdu::PData {
                        data: vec![PDataValue {
                            presentation_context_id: pc_id,
                            value_type: PDataValueType::Command,
                            is_last: true,
                            data: build_c_cancel_rq(message_id),
                        }],
                    })?;
                    cancelled = true;
                    exchange.cancel_unconfirmed = true;
                }
                continue;
            }
            0x0000 => break,
            0xFE00 => {
                debug!("C-FIND cancelled by PACS");
                exchange.cancel_unconfirmed = false;
                break;
            }
            // The page is complete: how the PACS ends a cancelled query no
            // longer matters to it.
            _ if cancelled => {
                debug!(status = format!("0x{status:04X}"), "C-FIND ended after C-CANCEL");
                break;
            }
            _ => {
                let comment = parse_error_comment(&cmd_bytes);
                warn!(status = format!("0x{status:04X}"), comment = comment.as_deref(), "C-FIND returned non-success status");
                return Err(find_failure(status, comment));
            }
        }
    }

    if cancelled {
        debug!(count = results.len(), discarded, "C-FIND complete, cut at its page");
    } else {
        debug!(count = results.len(), "C-FIND complete");
    }
    Ok(results)
}

/// The error for a C-FIND failure status. A query the PACS refused with an
/// Error Comment (0000,0902) is a bad query, as the archive's own refusals
/// are: the comment is the only place it says which key it would not match.
fn find_failure(status: u16, comment: Option<String>) -> GatewayError {
    match comment {
        Some(comment) if status == 0xA900 || (0xC000..=0xCFFF).contains(&status) => {
            GatewayError::BadQuery(comment)
        }
        _ => GatewayError::DimseStatus(status),
    }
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
