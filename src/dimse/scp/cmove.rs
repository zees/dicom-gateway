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
//! C-MOVE-RQ handler.

use std::io::{Read, Write};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_ul::association::{Association, server::ServerAssociation, CloseSocket, SyncAssociation};
use tracing::{info, warn};

use crate::audit::{context::Parties, Actor, AlertKind};
use crate::backend::Backend;
use crate::config::{cmove_associations, Config, DimseClientConfig, MoveDestinationConfig, RetrieveMethod};
use crate::dimse::{
    build_cmove_rsp_command, DimseCommand,
    STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_MOVE_DESTINATION_UNKNOWN, STATUS_PENDING, STATUS_SUCCESS,
    STATUS_WARNING_SUBOP_INCOMPLETE,
};
use crate::perf::OpMeter;
use crate::push::{execute_push, PushDelivery};
use crate::tui::GatewayState;

use super::mapping::{query_level, split_uid_list};
use super::pdu::{decode_dataset, send_command};

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_cmove<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    config: &Config,
    peer_ip: &str,
    gateway: &Arc<GatewayState>,
    token: Option<&str>,
    meter: &OpMeter,
    parties: Option<&Parties>,
) -> Result<u16>
where
    S: Read + Write + CloseSocket + Send,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let destination = cmd.move_destination.trim().to_string();
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, destination = %destination, "Processing C-MOVE-RQ");
    if let Some(scope) = crate::push::extract_scope(&identifier, &level) {
        meter.scope_id(&scope);
    }

    // ── Auto-route: RET<port> → peer IP, extracted port, no TLS ─────────────
    let dest_cfg: MoveDestinationConfig = if let Some(port_str) = destination
        .to_ascii_uppercase()
        .strip_prefix("RET")
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
    {
        let port: u16 = port_str
            .parse()
            .map_err(|_| anyhow!("RET destination port overflow: {}", port_str))?;
        // The auto-route connects back without TLS, which ITI-19 strict mode
        // forbids; no configuration check can see it coming.
        if config.atna.enforce {
            warn!(destination = %destination, host = %peer_ip, "C-MOVE auto-route refused: [atna] enforce requires TLS");
            if let Some(audit) = gateway.audit() {
                let caller = Actor::dicom_node(assoc.peer_ae_title().trim(), Some(peer_ip.to_string()), None);
                audit.peer_alert(
                    AlertKind::UseOfRestrictedFunction,
                    peer_ip,
                    caller,
                    format!("C-MOVE to {destination} refused: the auto-route has no TLS and [atna] enforce is on"),
                );
            }
            let rsp = build_cmove_rsp_command(
                &cmd.affected_sop_class, cmd.message_id, STATUS_MOVE_DESTINATION_UNKNOWN, 0, 0, 0, 0,
            );
            tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp)))?;
            return Ok(STATUS_MOVE_DESTINATION_UNKNOWN);
        }
        info!(destination = %destination, host = %peer_ip, port, "C-MOVE auto-route via RET<port>");
        MoveDestinationConfig {
            ae_title: destination.clone(),
            host: Some(peer_ip.to_string()),
            port: Some(port),
            send_rs_url: None,
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            max_associations: None,
        }
    } else {
        config
            .move_destinations
            .iter()
            .find(|d| d.ae_title.trim().eq_ignore_ascii_case(&destination))
            .ok_or_else(|| anyhow!("Unknown move destination AE title: {:?}", destination))?
            .clone()
    };

    // Require DIMSE host/port — destinations with only a send_rs_url cannot be
    // reached via C-STORE and produce a clear error before any retrieval.
    let dest_host = dest_cfg.host.clone()
        .ok_or_else(|| anyhow!("C-MOVE destination {:?} has no DIMSE host configured", dest_cfg.ae_title))?;
    let dest_port = dest_cfg.port
        .ok_or_else(|| anyhow!("C-MOVE destination {:?} has no DIMSE port configured", dest_cfg.ae_title))?;

    let dest_addr = format!("{dest_host}:{dest_port}");
    let dest_aet  = dest_cfg.ae_title.clone();
    // The move destination is a third node: the instances go there, asked
    // for by the C-MOVE caller.
    let audit = parties.map(|p| p.outbound(Some(Actor::dicom_node(&dest_aet, Some(dest_host.clone()), None))));
    let cstore_cfg = DimseClientConfig {
        host: dest_host,
        port: dest_port,
        calling_ae_title: config.frontend.scp.ae_title.clone(),
        called_ae_title: dest_aet.clone(),
        max_connections: 1,
        acquire_timeout_secs: 300,
        max_pdu_length: 262_144,
        parallel_retrieve_threshold: 0,
        retrieve_associations: 4,
        idle_association_secs: 0,
        use_tls: Some(dest_cfg.tls_server_name.is_some()),
        tls_server_name: dest_cfg.tls_server_name.clone(),
        tls_ca_cert: dest_cfg.tls_ca_cert.clone(),
        tls_client_cert: dest_cfg.tls_client_cert.clone(),
        tls_client_key: dest_cfg.tls_client_key.clone(),
        // A C-MOVE destination is its own peer, not the configured backend, so
        // the backend's fallback token does not apply to it.
        auth_token: None,
        retrieve_method: RetrieveMethod::CGet,
        move_aet: None,
        move_port: None,
        // Private classes the operator listed for the PACS: a backend that
        // cannot list the classes it holds may still deliver them.
        extra_sop_classes: config.dimse_client.as_ref()
            .map(|dc| dc.extra_sop_classes.clone())
            .unwrap_or_default(),
        // The backend's service switches describe the PACS, not this peer.
        disabled_services: Vec::new(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };

    let originator_aet = assoc.peer_ae_title().trim().to_string();
    let delivery = PushDelivery::DimseCStore {
        cfg: cstore_cfg,
        gateway: Arc::clone(gateway),
        move_originator: Some((originator_aet, cmd.message_id)),
        dest_aet: dest_aet.clone(),
        dest_addr,
        associations: cmove_associations(&config.frontend.scp, &dest_cfg),
    };

    // One scope entry per UID of the identifier's unique key (usually just
    // one). execute_push calls backend.retrieve() for each, which expands to
    // all instances within that study / series / instance. Every finished
    // sub-operation is reported with a pending C-MOVE-RSP.
    let matches = split_uid_list(&identifier, &level);
    let mut requestor_gone = false;
    let result = execute_push(backend, &matches, &level, delivery, token, meter, audit, |progress| {
        if requestor_gone {
            return;
        }
        let rsp = build_cmove_rsp_command(
            &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
            progress.remaining, progress.completed, progress.failed, progress.warning,
        );
        if let Err(e) = tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp))) {
            // The final response fails the same way, and the handler aborts.
            warn!(msg_id = cmd.message_id, error = %e, "C-MOVE: pending response failed; sending no more");
            requestor_gone = true;
        }
    }).await;

    // Apply C-MOVE terminal status rules (PS3.4 Table C.4-2).
    // "No sub-operations" (completed=0, failed=0) is SUCCESS for C-MOVE,
    // unlike SEND-RS where an empty find is Failure.
    let final_status = if result.failed == 0 && result.warning == 0 {
        STATUS_SUCCESS
    } else if result.completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(
        msg_id = cmd.message_id,
        completed = result.completed,
        failed = result.failed,
        "Sending C-MOVE-RSP final"
    );
    let rsp = build_cmove_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, final_status,
        0, result.completed, result.failed, result.warning,
    );
    tokio::task::block_in_place(|| meter.delivery(|| send_command(assoc, ctx_id, rsp)))?;
    Ok(final_status)
}
