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
//! C-ECHO SCU implementation (DIMSE verification).
//!
//! This module is synchronous and must run on a blocking thread.

use std::io::{Read, Write};

use dicom_ul::{
    association::CloseSocket,
    pdu::{PDataValue, PDataValueType, Pdu},
    ClientAssociation,
};

use crate::dimse::{build_cecho_rq_command, STATUS_SUCCESS, VERIFICATION_SOP_CLASS};
use crate::error::{GatewayError, Result};

fn find_verification_pc<S: Read + Write + CloseSocket>(assoc: &ClientAssociation<S>) -> Result<u8> {
    assoc
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == VERIFICATION_SOP_CLASS)
        .map(|pc| pc.id)
        .ok_or(GatewayError::NoPresentationContext(VERIFICATION_SOP_CLASS))
}

fn send<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>, pdu: Pdu) -> Result<()> {
    assoc.send(&pdu).map_err(|e| GatewayError::Dimse(e.to_string()))
}

fn collect_command<S: Read + Write + CloseSocket>(assoc: &mut ClientAssociation<S>) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        let received = crate::perf::dimse::receiving(|| assoc.receive());
        match received.map_err(|e| GatewayError::Dimse(e.to_string()))? {
            Pdu::PData { data } => {
                for item in data {
                    if item.value_type == PDataValueType::Command {
                        buf.extend_from_slice(&item.data);
                        if item.is_last {
                            return Ok(buf);
                        }
                    }
                }
            }
            _ => return Err(GatewayError::UnexpectedPdu),
        }
    }
}

pub fn execute_cecho<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    message_id: u16,
) -> Result<()> {
    let pc_id = find_verification_pc(assoc)?;
    let cmd = build_cecho_rq_command(VERIFICATION_SOP_CLASS, message_id);

    send(
        assoc,
        Pdu::PData {
            data: vec![PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: cmd,
            }],
        },
    )?;
    crate::perf::dimse::requested();

    let rsp = collect_command(assoc)?;
    let parsed = crate::dimse::DimseCommand::parse(&rsp)
        .map_err(|e| GatewayError::DicomParse(e.to_string()))?;
    if parsed.status != STATUS_SUCCESS {
        return Err(GatewayError::DimseStatus(parsed.status));
    }

    Ok(())
}
