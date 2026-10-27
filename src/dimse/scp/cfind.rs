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
//! C-FIND-RQ handler.

use std::io::{Read, Write};

use anyhow::Result;
use dicom_ul::association::{server::ServerAssociation, CloseSocket, SyncAssociation};
use tracing::{debug, info};

use crate::audit::{context::{InstanceIds, Parties}, Outcome, QueryPayload};
use crate::backend::{Backend, BackendTrait, FindQuery};
use crate::perf::OpMeter;
use crate::dimse::{build_cfind_rsp_command, DimseCommand, STATUS_PENDING, STATUS_SUCCESS};

use super::mapping::{cget_uids, query_level};
use super::pdu::{decode_dataset, encode_dataset, send_command, send_data};

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_cfind<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<&Parties>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    // The identifier as it came, which is what the audit record carries.
    let record = |patient, outcome, reached_backend| {
        if let Some(parties) = audit {
            let query = QueryPayload { bytes: id_bytes.to_vec(), transfer_syntax: Some(ts_uid.to_string()) };
            parties.query(&cmd.affected_sop_class, query, patient, outcome, reached_backend);
        }
    };
    let identifier = match tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid)) {
        Ok(identifier) => identifier,
        Err(e) => {
            record(None, Outcome::SeriousFailure, false);
            return Err(e);
        }
    };
    let patient = audit.and_then(|_| InstanceIds::from_object(&identifier).patient);
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-FIND-RQ");

    for elem in identifier.iter() {
        let tag = elem.header().tag;
        if let Ok(val) = elem.value().to_str() {
            if !val.trim().is_empty() {
                debug!(tag = %tag, value = %val, "C-FIND identifier attribute (with value)");
            } else {
                debug!(tag = %tag, "C-FIND identifier attribute (empty)");
            }
        }
    }

    let (study_uid, series_uid, sop_uid) = cget_uids(&identifier);
    meter.scope(study_uid.as_deref(), series_uid.as_deref(), sop_uid.as_deref());

    let query = FindQuery { level: level.clone(), identifier, max_results: None };
    // Context, not a new error: a refused query must reach the caller as one.
    let found = meter.backend(backend.find(&query, token)).await;
    record(patient, if found.is_ok() { Outcome::Success } else { Outcome::SeriousFailure }, true);
    let matches = found.map_err(|e| e.context("C-FIND backend error"))?;

    let total = matches.len();
    meter.instances(total as u64);
    for (i, dataset) in matches.iter().enumerate() {
        let (cmd_bytes, data_bytes) = tokio::task::block_in_place(|| {
            let data_bytes = encode_dataset(dataset, ts_uid)?;
            let cmd_bytes = build_cfind_rsp_command(
                &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING, true,
            );
            Ok::<_, anyhow::Error>((cmd_bytes, data_bytes))
        })?;

        debug!(msg_id = cmd.message_id, match_index = i, of_total = total,
               bytes = data_bytes.len(), "Sending C-FIND-RSP pending");
        meter.bytes(data_bytes.len() as u64);
        tokio::task::block_in_place(|| meter.delivery(|| -> Result<()> {
            send_command(assoc, ctx_id, cmd_bytes)?;
            send_data(assoc, ctx_id, data_bytes)
        }))?;
        meter.first();
    }

    info!(msg_id = cmd.message_id, matches = total, "Sending C-FIND-RSP success");
    let cmd_bytes = build_cfind_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, STATUS_SUCCESS, false,
    );
    tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, cmd_bytes)))?;
    Ok(())
}
