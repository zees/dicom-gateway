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
//! C-MOVE SCU implementation (DIMSE PS3.4 §C.4.2).
//!
//! The PACS answers a C-MOVE-RQ by opening **new** connections back to the
//! caller and sending C-STORE-RQ sub-operations there. Those arrive at the
//! process-wide [`move_listener::CMoveListener`], which every move registers
//! with before its C-MOVE-RQ goes out; this module sends the request, drains
//! the C-MOVE-RSPs until a terminal status, and pumps the instances the
//! listener routes to the move into the consumer while it does.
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
    client::STUDY_ROOT_MOVE,
    cget::CGetResult,
    encode::{
        build_c_move_rq, identifier_for_context, parse_command_field, parse_command_response,
        parse_failed_suboperations,
    },
    move_listener::MoveTicket,
};
use crate::error::{GatewayError, Result};

// ─── Public API ───────────────────────────────────────────────────────────────

/// Execute a Study Root C-MOVE, handing every instance the PACS sends back for
/// it to `on_instance` as it arrives at the shared sub-operation listener —
/// before that sub-operation is acknowledged, so a slow consumer throttles the
/// PACS via DIMSE flow control. Return `false` from the callback to stop
/// accepting instances (the consumer is gone).
///
/// `assoc` must already be established with Study Root C-MOVE negotiated.
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset containing
/// QueryRetrieveLevel and the relevant UID(s). `ticket` is this move's place in
/// the listener: it carries the Message ID the C-MOVE-RQ goes out with, the AE
/// title named as its Move Destination, and the instances routed back to it.
///
/// Returns the failed sub-operations: those the PACS reported, and any the
/// listener could not attribute to a move while this one was in flight.
pub fn execute_cmove_with<S, F>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    ticket: &MoveTicket,
    identifier_bytes: Vec<u8>,
    mut on_instance: F,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    F: FnMut(CGetResult) -> bool + Send,
{
    let mut loop_result: Result<u16> = Ok(0);
    std::thread::scope(|scope| {
        // The instances arrive on the listener's own threads, so pumping them
        // into the consumer has to run beside the response loop, not after it.
        let pump = scope.spawn(|| ticket.drain(&mut on_instance));

        // Must not early-return inside the scope: the move is always finished
        // and the pump always joined, whatever the response loop's outcome.
        loop_result = drive_cmove_rsp_loop(
            assoc,
            pc_id,
            ticket.message_id(),
            identifier_bytes,
            ticket.destination_aet(),
        );

        // The PACS has answered: no more instances are expected, which is what
        // ends the pump.
        ticket.finish();
        let _ = pump.join();
    });

    debug!("C-MOVE complete");
    let failed = loop_result?;
    Ok(failed.max(u16::try_from(ticket.unattributed()).unwrap_or(u16::MAX)))
}

/// Send the C-MOVE-RQ and drain C-MOVE-RSP messages until a terminal status.
/// Returns the failed sub-operations the PACS reports with a warning (0xB000).
pub(super) fn drive_cmove_rsp_loop<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
    move_aet: &str,
) -> Result<u16> {
    let mut failed: u16 = 0;
    let identifier_bytes = identifier_for_context(assoc, pc_id, identifier_bytes)?;
    let cmd = build_c_move_rq(STUDY_ROOT_MOVE, move_aet, message_id);
    debug!(pc_id, message_id, move_aet, len = cmd.len(), "Sending C-MOVE-RQ command");

    assoc
        .send(&Pdu::PData {
            data: vec![
                PDataValue {
                    presentation_context_id: pc_id,
                    value_type: PDataValueType::Command,
                    is_last: true,
                    data: cmd,
                },
                PDataValue {
                    presentation_context_id: pc_id,
                    value_type: PDataValueType::Data,
                    is_last: true,
                    data: identifier_bytes,
                },
            ],
        })
        .map_err(|e| GatewayError::Dimse(format!("C-MOVE: send RQ: {e}")))?;
    crate::perf::dimse::requested();

    'recv: loop {
        let received = crate::perf::dimse::receiving(|| assoc.receive());
        match received.map_err(GatewayError::dimse)? {
            Pdu::PData { data } => {
                // Find the command PDV.
                let cmd_bytes = data
                    .into_iter()
                    .find(|pdv| pdv.value_type == PDataValueType::Command)
                    .map(|pdv| pdv.data);

                let Some(cmd_bytes) = cmd_bytes else { continue 'recv };

                let cmd_field = parse_command_field(&cmd_bytes)
                    .map_err(|e| GatewayError::DicomParse(e.to_string()))?;

                // We only expect C-MOVE-RSP (0x8021) here.
                if cmd_field != 0x8021 {
                    warn!(cmd_field = format!("0x{cmd_field:04X}"), "Unexpected command in C-MOVE response loop");
                    continue 'recv;
                }

                let (status, _) = parse_command_response(&cmd_bytes)
                    .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
                debug!(status = format!("0x{status:04X}"), "C-MOVE-RSP");

                match status {
                    0xFF00 | 0xFF01 => continue 'recv, // pending
                    0x0000 => break 'recv,              // success
                    0xB000 => {
                        failed = parse_failed_suboperations(&cmd_bytes)
                            .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
                        warn!(failed, "C-MOVE completed with warnings (0xB000)");
                        break 'recv;
                    }
                    _ => {
                        warn!(status = format!("0x{status:04X}"), "C-MOVE non-success status");
                        return Err(GatewayError::DimseStatus(status));
                    }
                }
            }
            // Without a final C-MOVE-RSP the move is incomplete, however
            // the association ended: instances may never have been sent.
            Pdu::ReleaseRQ => {
                let _ = assoc.send(&Pdu::ReleaseRP);
                return Err(GatewayError::Dimse(
                    "C-MOVE: PACS released the association before the final response".into(),
                ));
            }
            Pdu::ReleaseRP | Pdu::AbortRQ { .. } => {
                return Err(GatewayError::Dimse(
                    "C-MOVE: PACS ended the association before the final response".into(),
                ));
            }
            _ => {}
        }
    }
    Ok(failed)
}

/// Find the presentation context ID for Study Root C-MOVE on an already-established
/// client association.
pub fn find_study_root_move_pc<S: Read + Write + CloseSocket>(
    assoc: &ClientAssociation<S>,
) -> Result<u8> {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == STUDY_ROOT_MOVE)
        .map(|pc| pc.id)
        .ok_or(GatewayError::NoPresentationContext(STUDY_ROOT_MOVE))
}
