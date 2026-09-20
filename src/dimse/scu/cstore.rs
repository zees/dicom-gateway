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
//! C-STORE SCU implementation (DIMSE PS3.4 §B.2).
//!
//! Used by STOW-RS to push incoming DICOM instances to the PACS.
//!
//! **This module is fully synchronous** — callers must run it inside
//! `tokio::task::spawn_blocking`.

use std::io::{Read, Write};

use dicom_ul::{
    association::CloseSocket,
    pdu::{PDataValue, PDataValueType, Pdu},
    ClientAssociation,
};
use tracing::debug;

use super::encode::{build_c_store_rq, parse_command_response};
use crate::error::{GatewayError, Result};

// ─── PC lookup ───────────────────────────────────────────────────────────────

/// Find the presentation-context ID accepted for `abstract_syntax`, or `None`
/// if the PACS rejected it.
#[cfg(test)]
pub fn find_pc_for_abstract_syntax<S: Read + Write + CloseSocket>(
    assoc: &ClientAssociation<S>,
    abstract_syntax: &str,
) -> Option<u8> {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == abstract_syntax)
        .map(|pc| pc.id)
}

// ─── Public API ───────────────────────────────────────────────────────────────

/// Send a single DICOM instance to the PACS via C-STORE-RQ and await the RSP.
///
/// `dataset_bytes` must be encoded in the transfer syntax that was negotiated
/// for `pc_id` (check `assoc.presentation_contexts()` after association
/// establishment).
pub fn execute_cstore<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    sop_class: &str,
    sop_instance: &str,
    dataset_bytes: bytes::Bytes,
    message_id: u16,
    move_originator: Option<(&str, u16)>,
) -> Result<()> {
    // The dataset going out and its C-STORE-RSP are one phase: what the peer
    // costs to send to. The command PDU before it is a few dozen bytes.
    let _sending = crate::perf::dimse::sending_span();
    crate::perf::dimse::sent(dataset_bytes.len());

    let cmd = build_c_store_rq(sop_class, sop_instance, message_id, move_originator);
    debug!(
        pc_id,
        message_id,
        sop_instance,
        dataset_len = dataset_bytes.len(),
        "Sending C-STORE-RQ"
    );

    let max_pdu = assoc.acceptor_max_pdu_length().saturating_sub(100) as usize;

    if cmd.len() + dataset_bytes.len() < max_pdu {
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
                        // dicom-ul wants Vec; bounded by max_pdu on this branch.
                        data: dataset_bytes.to_vec(),
                    },
                ],
            })
            .map_err(|e| GatewayError::Dimse(e.to_string()))?;
    } else {
        assoc
            .send(&Pdu::PData {
                data: vec![PDataValue {
                    presentation_context_id: pc_id,
                    value_type: PDataValueType::Command,
                    is_last: true,
                    data: cmd,
                }],
            })
            .map_err(|e| GatewayError::Dimse(e.to_string()))?;

        let mut pdata = assoc.send_pdata(pc_id);
        pdata.write_all(&dataset_bytes)?;
        // drop flushes the final fragment
    }

    let rsp_pdu = assoc
        .receive()
        .map_err(|e| GatewayError::Dimse(e.to_string()))?;

    let cmd_bytes = match rsp_pdu {
        Pdu::PData { data } => data
            .into_iter()
            .find(|v| v.value_type == PDataValueType::Command)
            .map(|v| v.data)
            .unwrap_or_default(),
        other => {
            return Err(GatewayError::Dimse(format!(
                "Expected PData for C-STORE-RSP, got {other:?}"
            )));
        }
    };

    let (status, _) = parse_command_response(&cmd_bytes)
        .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
    debug!(status = format!("0x{status:04X}"), sop_instance, "C-STORE-RSP");

    match status {
        0x0000 => Ok(()),
        0x0001 | 0x0107 | 0x0116 | 0xB000..=0xBFFF => {
            debug!(status = format!("0x{status:04X}"), "C-STORE warning");
            Ok(())
        }
        _ => Err(GatewayError::DimseStatus(status)),
    }
}
