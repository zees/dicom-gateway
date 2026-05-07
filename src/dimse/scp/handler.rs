/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! Per-connection DICOM association handler.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_ul::{
    association::{
        server::{ServerAssociation, ServerAssociationOptions},
        Association, CloseSocket, SyncAssociation,
    },
    pdu::{
        writer::write_pdu,
        AssociationRJ, AssociationRJResult, AssociationRJServiceProviderPresentationReason,
        AssociationRJSource, Pdu, PDataValue, PDataValueType, UserIdentityType,
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    backend::{Backend, BackendTrait, FindQuery, InstanceData, InstanceId},
    config::{Config, DimseClientConfig},
    dimse::auth::BrokerAccessControl,
    dimse::scu::{
        client::{establish_association_cstore, establish_association_cstore_tls},
        cstore::{execute_cstore, find_pc_for_abstract_syntax},
    },
    tui::{BrokerState, ScpAssocGuard, ScpOp},
    tui::state::TransferEntry,
};
use crate::dimse::{
    build_cfind_rsp_command, build_cget_rsp_command, build_cmove_rsp_command,
    build_cstore_rq_command, build_cstore_rsp_command, build_cecho_rsp_command,
    C_FIND_RQ, C_GET_RQ, C_MOVE_RQ, C_STORE_RQ, C_ECHO_RQ,
    DimseCommand, EXPLICIT_VR_LE, IMPLICIT_VR_LE,
    PATIENT_ROOT_FIND, PATIENT_ROOT_GET, PATIENT_ROOT_MOVE,
    STATUS_FAILURE, STATUS_FAILURE_CANNOT_UNDERSTAND, STATUS_PENDING, STATUS_SUCCESS,
    STATUS_WARNING_SUBOP_INCOMPLETE, STORAGE_SOP_CLASSES,
    STUDY_ROOT_FIND, STUDY_ROOT_GET, STUDY_ROOT_MOVE,
    VERIFICATION_SOP_CLASS,
};
use super::mapping::{cget_uids, query_level};

// ── Sub-op instances ──────────────────────────────────────────────────────────

/// A fully-encoded instance ready to be forwarded via C-STORE to a move destination.
struct CmoveItem {
    sop_class_uid: String,
    sop_instance_uid: String,
    study_instance_uid: String,
    series_instance_uid: String,
    dataset_bytes: Vec<u8>,
    transfer_syntax: String,
}

/// Extract Study and Series Instance UIDs from raw dataset bytes.
/// Returns empty strings on failure — used for non-blocking transfer recording only.
fn extract_transfer_uids(data: &[u8], ts: &str) -> (String, String) {
    use dicom_core::Tag;
    const STUDY_UID:  Tag = Tag(0x0020, 0x000D);
    const SERIES_UID: Tag = Tag(0x0020, 0x000E);
    match decode_dataset(data, ts) {
        Ok(obj) => {
            let st = obj.element_opt(STUDY_UID)
                .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
                .unwrap_or_default();
            let se = obj.element_opt(SERIES_UID)
                .ok().flatten().and_then(|e| e.to_str().ok().map(|s| s.trim().to_string()))
                .unwrap_or_default();
            (st, se)
        }
        Err(_) => (String::new(), String::new()),
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

pub async fn handle_connection(
    socket: TcpStream,
    config: &Config,
    backend: &Backend,
    tls_config: Option<Arc<rustls::ServerConfig>>,
    guard: ScpAssocGuard,
) -> Result<()> {
    let peer = socket
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let peer_ip = socket
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "unknown".to_string());

    info!(peer = %peer, "Accepted DICOM connection");

    let access_ctrl = BrokerAccessControl::new(
        config.auth.as_ref().map(|a| Arc::new(a.clone()))
    );

    let mut opts = ServerAssociationOptions::new()
        .ae_access_control(access_ctrl)
        .ae_title(config.frontend.scp.ae_title.as_str())
        .with_abstract_syntax(STUDY_ROOT_FIND)
        .with_abstract_syntax(PATIENT_ROOT_FIND)
        .with_abstract_syntax(STUDY_ROOT_GET)
        .with_abstract_syntax(PATIENT_ROOT_GET)
        .with_abstract_syntax(STUDY_ROOT_MOVE)
        .with_abstract_syntax(PATIENT_ROOT_MOVE)
        .with_abstract_syntax(VERIFICATION_SOP_CLASS)
        .with_transfer_syntax(EXPLICIT_VR_LE)
        .with_transfer_syntax(IMPLICIT_VR_LE)
        .max_pdu_length(config.frontend.scp.max_pdu_length);

    for sop in STORAGE_SOP_CLASSES {
        opts = opts.with_abstract_syntax(*sop);
    }

    if let Some(tls) = tls_config {
        let assoc = tokio::task::block_in_place(|| {
            opts.tls_config(tls)
                .establish_tls(socket)
                .map_err(|e| anyhow!("TLS association negotiation failed: {}", e))
        })?;
        let token = extract_jwt_from_assoc(&assoc);
        return run_association(assoc, peer, peer_ip, config, backend, guard, token).await;
    }

    let assoc = tokio::task::block_in_place(|| {
        opts.establish(socket)
            .map_err(|e| anyhow!("Association negotiation failed: {}", e))
    })?;
    let token = extract_jwt_from_assoc(&assoc);
    run_association(assoc, peer, peer_ip, config, backend, guard, token).await
}

fn extract_jwt_from_assoc<S>(assoc: &ServerAssociation<S>) -> Option<String> {
    assoc.user_identity()
        .filter(|id| id.identity_type() == UserIdentityType::Jwt)
        .and_then(|id| {
            let bytes = id.primary_field();
            std::str::from_utf8(&bytes).ok().map(String::from)
        })
}

async fn run_association<S>(
    mut assoc: ServerAssociation<S>,
    peer: String,
    peer_ip: String,
    config: &Config,
    backend: &Backend,
    guard: ScpAssocGuard,
    token: Option<String>,
) -> Result<()>
where
    S: Read + Write + CloseSocket + Send + 'static,
    ServerAssociation<S>: SyncAssociation<S>,
{
    guard.set_aet(assoc.peer_ae_title().trim());
    info!(peer = %peer, peer_ae = assoc.peer_ae_title(), "Association established");
    debug!(
        acceptor_max_pdu = assoc.acceptor_max_pdu_length(),
        requestor_max_pdu = assoc.requestor_max_pdu_length(),
        "PDU length negotiation"
    );

    for pc in assoc.presentation_contexts() {
        use dicom_ul::pdu::PresentationContextResultReason;
        if pc.reason == PresentationContextResultReason::Acceptance {
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   transfer_syntax = %pc.transfer_syntax, "Presentation context accepted");
        } else {
            debug!(ctx_id = pc.id, abstract_syntax = %pc.abstract_syntax,
                   reason = ?pc.reason, "Presentation context rejected");
        }
    }

    // ── AET / IP filtering (archive mode only) ────────────────────────────────
    if let Backend::LocalArchive(_) = backend
        && let Some(arc_cfg) = &config.archive
            && !arc_cfg.accept_any_aet {
                let peer_aet = assoc.peer_ae_title().trim().to_string();
                let allowed = arc_cfg.allowed_callers.iter().any(|c| {
                    let aet_ok = c.aet.as_deref().is_none_or(|a| a.trim() == peer_aet.as_str());
                    let ip_ok  = c.ip.as_deref().is_none_or(|i| i.trim() == peer_ip.as_str());
                    aet_ok && ip_ok
                });
                if !allowed {
                    warn!(peer_aet = %peer_aet, peer_ip = %peer_ip,
                          "Caller not in allowed list; aborting association");
                    let _ = tokio::task::block_in_place(|| assoc.abort());
                    return Ok(());
                }
            }

    // ── Main receive loop ─────────────────────────────────────────────────────
    loop {
        let msg = match tokio::task::block_in_place(|| receive_message(&mut assoc)) {
            Ok(m) => m,
            Err(e) => {
                error!(error = %e, "Error receiving DIMSE message; aborting association");
                let _ = tokio::task::block_in_place(|| assoc.abort());
                break;
            }
        };

        match msg {
            AssocMessage::CFind { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-FIND-RQ received");
                guard.set_op(ScpOp::CFind);
                if let Err(e) = handle_cfind(&mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend, token.as_deref()).await {
                    error!(error = %e, "C-FIND processing error");
                    let rsp = build_cfind_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND, false,
                    );
                    let _ = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp));
                }
                guard.set_op(ScpOp::Idle);
            }
            AssocMessage::CGet { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-GET-RQ received");
                guard.set_op(ScpOp::CGet);
                let (peer_addr, peer_aet) = guard.peer_info();
                if let Err(e) = handle_cget(
                    &mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend,
                    guard.broker_state(), &peer_aet, &peer_addr, token.as_deref(),
                ).await {
                    error!(error = %e, "C-GET processing error");
                    let rsp = build_cget_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND, 0, 0, 0, 0,
                    );
                    let _ = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp));
                }
                guard.set_op(ScpOp::Idle);
            }
            AssocMessage::CMove { cmd, id_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       destination = %cmd.move_destination, ctx_id, ts = %ts_uid, "C-MOVE-RQ received");
                guard.set_op(ScpOp::CMove);
                if let Err(e) = handle_cmove(
                    &mut assoc, &cmd, &id_bytes, ctx_id, &ts_uid, backend, config, &peer_ip,
                    guard.broker_state(), token.as_deref(),
                ).await {
                    error!(error = %e, "C-MOVE processing error");
                    let rsp = build_cmove_rsp_command(
                        &cmd.affected_sop_class, cmd.message_id,
                        STATUS_FAILURE_CANNOT_UNDERSTAND, 0, 0, 0, 0,
                    );
                    let _ = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp));
                }
                guard.set_op(ScpOp::Idle);
            }
            AssocMessage::CEcho { cmd, ctx_id } => {
                debug!(msg_id = cmd.message_id, "C-ECHO-RQ received");
                guard.set_op(ScpOp::CEcho);
                if let Err(e) = handle_cecho(&mut assoc, &cmd, ctx_id, backend).await {
                    error!(error = %e, "C-ECHO processing error");
                }
                guard.set_op(ScpOp::Idle);
            }
            AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid } => {
                debug!(msg_id = cmd.message_id, sop_class = %cmd.affected_sop_class,
                       ctx_id, ts = %ts_uid, "C-STORE-RQ received");
                guard.set_op(ScpOp::CStore);
                let store_result = handle_cstore(&cmd, &data_bytes, &ts_uid, backend, token.as_deref()).await;
                guard.set_op(ScpOp::Idle);
                let status = match &store_result {
                    Ok(_) => STATUS_SUCCESS,
                    Err(e) => {
                        error!(error = %e, "C-STORE processing error");
                        STATUS_FAILURE_CANNOT_UNDERSTAND
                    }
                };
                // Send C-STORE-RSP before any recording work so the peer is not blocked.
                let rsp = build_cstore_rsp_command(
                    &cmd.affected_sop_class, cmd.message_id, status, &cmd.affected_sop_instance,
                );
                if let Err(e) = tokio::task::block_in_place(|| send_command(&mut assoc, ctx_id, rsp)) {
                    error!(error = %e, "Failed to send C-STORE-RSP");
                }
                // Fire-and-forget: record transfer after response is sent.
                if let Ok((study_uid, series_uid)) = store_result {
                    let bs = Arc::clone(guard.broker_state());
                    let (peer_addr, peer_aet) = guard.peer_info();
                    let sop_instance_uid = cmd.affected_sop_instance.clone();
                    let sop_class_uid    = cmd.affected_sop_class.clone();
                    let (final_study, final_series) = if study_uid.is_empty() {
                        extract_transfer_uids(&data_bytes, &ts_uid)
                    } else {
                        (study_uid, series_uid)
                    };
                    tokio::spawn(async move {
                        bs.push_incoming(TransferEntry {
                            seq: bs.next_seq(),
                            sop_instance_uid,
                            sop_class_uid,
                            study_instance_uid: final_study,
                            series_instance_uid: final_series,
                            peer_aet,
                            peer_addr,
                            incoming: true,
                            time: std::time::SystemTime::now(),
                        });
                    });
                }
            }
            AssocMessage::Release => {
                info!(peer = %peer, "Association released");
                if let Err(e) = tokio::task::block_in_place(|| {
                    assoc.send(&Pdu::ReleaseRP).map_err(|e| anyhow!("Release response failed: {}", e))
                }) {
                    warn!(error = %e, "Could not send A-RELEASE-RP (peer likely closed connection first)");
                }
                break;
            }
            AssocMessage::Abort => {
                warn!(peer = %peer, "Association aborted by peer");
                break;
            }
            AssocMessage::Unknown(field) => {
                warn!(command_field = field, "Unsupported DIMSE command; ignoring");
            }
        }
    }

    Ok(())
}

// ── Message receiving ─────────────────────────────────────────────────────────

enum AssocMessage {
    CFind  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CGet   { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CMove  { cmd: DimseCommand, id_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CStore { cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String },
    CEcho  { cmd: DimseCommand, ctx_id: u8 },
    Release,
    Abort,
    Unknown(u16),
}

fn receive_message<S>(assoc: &mut ServerAssociation<S>) -> Result<AssocMessage>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut data_bytes: Vec<u8> = Vec::new();
    let mut ctx_id: u8 = 0;
    let mut cmd_complete = false;
    let mut data_complete = false;

    loop {
        if cmd_complete {
            let cmd = DimseCommand::parse(&cmd_bytes)?;
            if !cmd.has_dataset() || data_complete {
                if cmd.command_field == C_ECHO_RQ {
                    return Ok(AssocMessage::CEcho { cmd, ctx_id });
                }
                let ts_uid = resolve_ts(assoc, ctx_id);
                return Ok(dispatch(cmd, data_bytes, ctx_id, ts_uid));
            }
        }

        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error: {}", e))?;

        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    log_pdv(&pdv);
                    match pdv.value_type {
                        PDataValueType::Command => {
                            ctx_id = pdv.presentation_context_id;
                            cmd_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { cmd_complete = true; }
                        }
                        PDataValueType::Data => {
                            data_bytes.extend_from_slice(&pdv.data);
                            if pdv.is_last { data_complete = true; }
                        }
                    }
                }
            }
            Pdu::ReleaseRQ => return Ok(AssocMessage::Release),
            Pdu::AbortRQ { .. } => return Ok(AssocMessage::Abort),
            other => {
                debug!("Ignoring unexpected PDU during message receive: {:?}", other);
            }
        }
    }
}

fn dispatch(cmd: DimseCommand, data_bytes: Vec<u8>, ctx_id: u8, ts_uid: String) -> AssocMessage {
    match cmd.command_field {
        C_FIND_RQ  => AssocMessage::CFind  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_GET_RQ   => AssocMessage::CGet   { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_MOVE_RQ  => AssocMessage::CMove  { cmd, id_bytes: data_bytes, ctx_id, ts_uid },
        C_STORE_RQ => AssocMessage::CStore { cmd, data_bytes, ctx_id, ts_uid },
        other      => AssocMessage::Unknown(other),
    }
}

// ── C-ECHO ────────────────────────────────────────────────────────────────────

async fn handle_cecho<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    ctx_id: u8,
    backend: &Backend,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let status = match backend.echo().await {
        Ok(_) => STATUS_SUCCESS,
        Err(e) => {
            warn!(error = %e, "Backend echo failed for C-ECHO");
            STATUS_FAILURE
        }
    };
    let rsp = build_cecho_rsp_command(&cmd.affected_sop_class, cmd.message_id, status);
    send_command(assoc, ctx_id, rsp)?;
    info!(msg_id = cmd.message_id, status, "C-ECHO-RSP sent");
    Ok(())
}

// ── C-STORE ───────────────────────────────────────────────────────────────────

async fn handle_cstore(
    cmd: &DimseCommand,
    data_bytes: &[u8],
    ts_uid: &str,
    backend: &Backend,
    token: Option<&str>,
) -> Result<(String, String)> {
    let instance = InstanceData {
        sop_class_uid: cmd.affected_sop_class.clone(),
        sop_instance_uid: cmd.affected_sop_instance.clone(),
        transfer_syntax: ts_uid.to_string(),
        bytes: data_bytes.to_vec(),
    };
    backend.store(&instance, token).await
        .map_err(|e| anyhow!("C-STORE backend error: {e}"))?;
    info!(msg_id = cmd.message_id, sop = %cmd.affected_sop_instance, "C-STORE stored via backend");
    Ok((String::new(), String::new()))
}

// ── C-FIND ────────────────────────────────────────────────────────────────────

async fn handle_cfind<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    token: Option<&str>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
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

    let query = FindQuery { level: level.clone(), identifier };
    let matches = backend.find(&query, token).await
        .map_err(|e| anyhow!("C-FIND backend error: {e}"))?;

    let total = matches.len();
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
        tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;
        tokio::task::block_in_place(|| send_data(assoc, ctx_id, data_bytes))?;
    }

    info!(msg_id = cmd.message_id, matches = total, "Sending C-FIND-RSP success");
    let cmd_bytes = build_cfind_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, STATUS_SUCCESS, false,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, cmd_bytes))?;
    Ok(())
}

// ── C-GET ─────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn handle_cget<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    broker: &Arc<BrokerState>,
    dest_aet: &str,
    dest_addr: &str,
    token: Option<&str>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, "Processing C-GET-RQ");

    let (study_uid, series_uid, sop_uid) = cget_uids(&identifier);
    let study_uid = study_uid.ok_or_else(|| anyhow!("C-GET-RQ missing StudyInstanceUID"))?;

    let id = match level.as_str() {
        "SERIES" => InstanceId::Series {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-GET SERIES missing SeriesInstanceUID"))?,
        },
        "IMAGE" => InstanceId::Instance {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SeriesInstanceUID"))?,
            sop_uid: sop_uid.ok_or_else(|| anyhow!("C-GET IMAGE missing SOPInstanceUID"))?,
        },
        other => {
            if other != "STUDY" && other != "PATIENT" {
                warn!(level = other, "Unknown QR level for C-GET; defaulting to STUDY");
            }
            InstanceId::Study { study_uid }
        }
    };

    let mut rx = backend.retrieve(&id, token).await
        .map_err(|e| anyhow!("C-GET backend retrieve error: {e}"))?;

    let mut completed: u16 = 0;
    let mut failed: u16 = 0;
    let mut warnings: u16 = 0;
    let mut next_msg_id: u16 = cmd.message_id.wrapping_add(1);

    use crate::backend::InstanceData;
    while let Some(result) = rx.recv().await {
        let instance = match result {
            Ok(i) => i,
            Err(e) => { error!(error = %e, "C-GET retrieve error"); failed += 1; continue; }
        };
        let InstanceData { sop_class_uid, sop_instance_uid, transfer_syntax, bytes } = instance;
        let (study_uid, series_uid) = extract_transfer_uids(&bytes, &transfer_syntax);
        match tokio::task::block_in_place(|| {
            do_cstore_subop_raw(
                assoc,
                &sop_class_uid,
                &sop_instance_uid,
                bytes,
                &transfer_syntax,
                &mut next_msg_id,
            )
        }) {
            Ok(status) => {
                update_counters(status, &mut completed, &mut failed, &mut warnings);
                if status == 0x0000 || status & 0xF000 == 0xB000 {
                    broker.push_outgoing(TransferEntry {
                        seq: broker.next_seq(),
                        sop_instance_uid,
                        sop_class_uid,
                        study_instance_uid: study_uid,
                        series_instance_uid: series_uid,
                        peer_aet: dest_aet.to_string(),
                        peer_addr: dest_addr.to_string(),
                        incoming: false,
                        time: std::time::SystemTime::now(),
                    });
                }
            }
            Err(e) => { error!(error = %e, "C-STORE sub-op failed"); failed += 1; }
        }

        let rsp = build_cget_rsp_command(
            &cmd.affected_sop_class, cmd.message_id, STATUS_PENDING,
            0, completed, failed, warnings,
        );
        tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
    }

    let final_status = if failed == 0 && warnings == 0 {
        STATUS_SUCCESS
    } else if completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(msg_id = cmd.message_id, completed, failed, warnings, "Sending C-GET-RSP final");
    let rsp = build_cget_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, final_status,
        0, completed, failed, warnings,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
    Ok(())
}

// ── C-MOVE ────────────────────────────────────────────────────────────────────

/// Send all `items` to the already-established C-STORE destination association.
/// Returns `(completed, failed, warnings)`. Must run inside `spawn_blocking`.
fn run_cmove_inner<S: Read + Write + CloseSocket>(
    mut assoc: dicom_ul::ClientAssociation<S>,
    items: Vec<CmoveItem>,
    move_originator_aet: String,
    move_originator_msg_id: u16,
    broker: Arc<BrokerState>,
    dest_aet: String,
    dest_addr: String,
) -> Result<(u16, u16, u16)> {
    let mut completed = 0u16;
    let mut failed = 0u16;
    let warnings = 0u16;

    for (msg_id, item) in items.into_iter().enumerate() {
        let pc_id = match find_pc_for_abstract_syntax(&assoc, &item.sop_class_uid) {
            Some(id) => id,
            None => {
                warn!(sop_class = %item.sop_class_uid, "No accepted presentation context for C-MOVE sub-op");
                failed += 1;
                continue;
            }
        };
        let sop_instance_uid   = item.sop_instance_uid.clone();
        let sop_class_uid      = item.sop_class_uid.clone();
        let study_instance_uid = item.study_instance_uid.clone();
        let series_instance_uid = item.series_instance_uid.clone();
        match execute_cstore(
            &mut assoc,
            pc_id,
            &item.sop_class_uid,
            &item.sop_instance_uid,
            item.dataset_bytes,
            (msg_id + 1) as u16,
            Some((move_originator_aet.as_str(), move_originator_msg_id)),
        ) {
            Ok(()) => {
                info!(sop_instance = %sop_instance_uid, "C-MOVE sub-op stored at destination");
                completed += 1;
                broker.push_outgoing(TransferEntry {
                    seq: broker.next_seq(),
                    sop_instance_uid,
                    sop_class_uid,
                    study_instance_uid,
                    series_instance_uid,
                    peer_aet: dest_aet.clone(),
                    peer_addr: dest_addr.clone(),
                    incoming: false,
                    time: std::time::SystemTime::now(),
                });
            }
            Err(e) => {
                warn!(sop_instance = %sop_instance_uid, error = %e, "C-MOVE sub-op failed at destination");
                failed += 1;
            }
        }
    }

    let _ = assoc.release();
    Ok((completed, failed, warnings))
}

#[allow(clippy::too_many_arguments)]
async fn handle_cmove<S>(
    assoc: &mut ServerAssociation<S>,
    cmd: &DimseCommand,
    id_bytes: &[u8],
    ctx_id: u8,
    ts_uid: &str,
    backend: &Backend,
    config: &Config,
    peer_ip: &str,
    broker: &Arc<BrokerState>,
    token: Option<&str>,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    use crate::config::MoveDestinationConfig;

    let destination = cmd.move_destination.trim().to_string();
    let identifier = tokio::task::block_in_place(|| decode_dataset(id_bytes, ts_uid))?;
    let level = query_level(&identifier).unwrap_or_else(|| "STUDY".to_string());
    info!(msg_id = cmd.message_id, level = %level, destination = %destination, "Processing C-MOVE-RQ");

    // ── Auto-route: RET<port> → peer IP, extracted port, no TLS ─────────────
    let dest_cfg: MoveDestinationConfig = if let Some(port_str) = destination
        .to_ascii_uppercase()
        .strip_prefix("RET")
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
    {
        let port: u16 = port_str
            .parse()
            .map_err(|_| anyhow!("RET destination port overflow: {}", port_str))?;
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
        }
    } else {
        config
            .move_destinations
            .iter()
            .find(|d| d.ae_title.trim().eq_ignore_ascii_case(&destination))
            .ok_or_else(|| anyhow!("Unknown move destination AE title: {:?}", destination))?
            .clone()
    };

    let (study_uid, series_uid, sop_uid) = cget_uids(&identifier);
    let study_uid = study_uid.ok_or_else(|| anyhow!("C-MOVE missing StudyInstanceUID"))?;

    let id = match level.as_str() {
        "SERIES" => InstanceId::Series {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-MOVE SERIES missing SeriesInstanceUID"))?,
        },
        "IMAGE" => InstanceId::Instance {
            study_uid,
            series_uid: series_uid.ok_or_else(|| anyhow!("C-MOVE IMAGE missing SeriesInstanceUID"))?,
            sop_uid: sop_uid.ok_or_else(|| anyhow!("C-MOVE IMAGE missing SOPInstanceUID"))?,
        },
        other => {
            if other != "STUDY" && other != "PATIENT" {
                warn!(level = other, "Unknown QR level for C-MOVE; defaulting to STUDY");
            }
            InstanceId::Study { study_uid }
        }
    };

    let mut rx = backend.retrieve(&id, token).await
        .map_err(|e| anyhow!("C-MOVE backend retrieve error: {e}"))?;

    // ── Collect instances from the backend ────────────────────────────────────
    // C-MOVE must establish the outbound C-STORE association before sending any
    // data, and association negotiation requires the full SOP-class list upfront.
    // We therefore drain the receiver completely before connecting to the destination.
    let mut items: Vec<CmoveItem> = Vec::new();
    let mut prefetch_failed: u16 = 0;

    while let Some(result) = rx.recv().await {
        match result {
            Err(e) => { warn!(error = %e, "C-MOVE: retrieve error for instance"); prefetch_failed += 1; }
            Ok(instance) => {
                let (study_uid, series_uid) = extract_transfer_uids(&instance.bytes, &instance.transfer_syntax);
                items.push(CmoveItem {
                    sop_class_uid: instance.sop_class_uid,
                    sop_instance_uid: instance.sop_instance_uid,
                    study_instance_uid: study_uid,
                    series_instance_uid: series_uid,
                    dataset_bytes: instance.bytes,
                    transfer_syntax: instance.transfer_syntax,
                });
            }
        }
    }

    info!(instances = items.len(), prefetch_failed, "C-MOVE: collected instances");

    // ── Forward to destination via C-STORE SCU ────────────────────────────────
    let (completed, mut failed, warnings) = if items.is_empty() {
        (0u16, 0u16, 0u16)
    } else {
        let mut sop_classes: Vec<(String, String)> = items
            .iter()
            .map(|i| (i.sop_class_uid.clone(), i.transfer_syntax.clone()))
            .collect();
        sop_classes.sort();
        sop_classes.dedup();

        let calling_ae = config.frontend.scp.ae_title.clone();
        let dest = dest_cfg.clone();
        let originator_aet = assoc.peer_ae_title().trim().to_string();
        let originator_msg_id = cmd.message_id;
        let broker_clone = Arc::clone(broker);
        let dest_aet_str  = dest_cfg.ae_title.clone();
        let dest_host = dest_cfg.host.clone()
            .ok_or_else(|| anyhow!("C-MOVE destination {:?} has no DIMSE host configured", dest_cfg.ae_title))?;
        let dest_port = dest_cfg.port
            .ok_or_else(|| anyhow!("C-MOVE destination {:?} has no DIMSE port configured", dest_cfg.ae_title))?;
        let dest_addr_str = format!("{dest_host}:{dest_port}");
        let tok = token.map(String::from);

        tokio::task::spawn_blocking(move || {
            let cfg = DimseClientConfig {
                host: dest.host.clone().unwrap_or_default(),
                port: dest.port.unwrap_or(104),
                calling_ae_title: calling_ae,
                called_ae_title: dest.ae_title.clone(),
                max_connections: 1,
                use_tls: Some(dest.tls_server_name.is_some()),
                tls_server_name: dest.tls_server_name.clone(),
                tls_ca_cert: dest.tls_ca_cert.clone(),
                tls_client_cert: dest.tls_client_cert.clone(),
                tls_client_key: dest.tls_client_key.clone(),
                retrieve_method: crate::config::RetrieveMethod::CGet,
                move_aet: None,
                move_port: None,
            };

            if cfg.use_tls_enabled() {
                run_cmove_inner(
                    establish_association_cstore_tls(&cfg, &sop_classes, tok.as_deref())
                        .map_err(|e| anyhow!("C-MOVE: cannot connect to {}: {}", dest.ae_title, e))?,
                    items,
                    originator_aet,
                    originator_msg_id,
                    broker_clone,
                    dest_aet_str,
                    dest_addr_str,
                )
            } else {
                run_cmove_inner(
                    establish_association_cstore(&cfg, &sop_classes, tok.as_deref())
                        .map_err(|e| anyhow!("C-MOVE: cannot connect to {}: {}", dest.ae_title, e))?,
                    items,
                    originator_aet,
                    originator_msg_id,
                    broker_clone,
                    dest_aet_str,
                    dest_addr_str,
                )
            }
        })
        .await
        .map_err(|e| anyhow!("C-MOVE spawn_blocking error: {}", e))??
    };

    failed += prefetch_failed;

    let final_status = if failed == 0 && warnings == 0 {
        STATUS_SUCCESS
    } else if completed == 0 {
        STATUS_FAILURE_CANNOT_UNDERSTAND
    } else {
        STATUS_WARNING_SUBOP_INCOMPLETE
    };

    info!(msg_id = cmd.message_id, completed, failed, warnings, "Sending C-MOVE-RSP final");
    let rsp = build_cmove_rsp_command(
        &cmd.affected_sop_class, cmd.message_id, final_status,
        0, completed, failed, warnings,
    );
    tokio::task::block_in_place(|| send_command(assoc, ctx_id, rsp))?;
    Ok(())
}

/// Send one C-STORE sub-op using raw bytes, transcoding only if the stored
/// transfer syntax differs from the negotiated one.
/// Must be called inside block_in_place.
fn do_cstore_subop_raw<S>(
    assoc: &mut ServerAssociation<S>,
    sop_class_uid: &str,
    sop_instance_uid: &str,
    raw: Vec<u8>,
    stored_ts: &str,
    next_msg_id: &mut u16,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let (store_ctx_id, negotiated_ts) = find_presentation_context(assoc, sop_class_uid)
        .ok_or_else(|| anyhow!("No presentation context for SOP class {}", sop_class_uid))?;

    let dataset_bytes = if stored_ts == negotiated_ts {
        raw
    } else {
        let object = decode_dataset(&raw, stored_ts)?;
        encode_dataset(&object, &negotiated_ts)?
    };

    let msg_id = *next_msg_id;
    *next_msg_id = next_msg_id.wrapping_add(1);

    let store_cmd = build_cstore_rq_command(sop_class_uid, msg_id, sop_instance_uid);
    let send_max_pdu = assoc.requestor_max_pdu_length();

    debug!(sop_instance = %sop_instance_uid, ctx_id = store_ctx_id,
           ts = %negotiated_ts, bytes = dataset_bytes.len(), "Sending C-STORE-RQ");

    send_command(assoc, store_ctx_id, store_cmd)?;
    send_data_chunked(assoc, store_ctx_id, dataset_bytes, send_max_pdu as usize)?;

    let status = receive_cstore_rsp(assoc)?;
    debug!(status, "C-STORE-RSP received");
    Ok(status)
}

fn update_counters(status: u16, completed: &mut u16, failed: &mut u16, warnings: &mut u16) {
    if status == 0x0000 {
        *completed += 1;
    } else if status & 0xF000 == 0xB000 {
        *completed += 1;
        *warnings += 1;
    } else {
        *failed += 1;
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn resolve_ts<S: Read + Write + CloseSocket>(assoc: &ServerAssociation<S>, ctx_id: u8) -> String {
    assoc.presentation_contexts().iter()
        .find(|pc| pc.id == ctx_id)
        .map(|pc| pc.transfer_syntax.clone())
        .unwrap_or_else(|| EXPLICIT_VR_LE.to_string())
}

fn log_pdv(pdv: &PDataValue) {
    debug!(ctx_id = pdv.presentation_context_id, value_type = ?pdv.value_type,
           is_last = pdv.is_last, bytes = pdv.data.len(), "P-DATA PDV");
}

fn find_presentation_context<S: Read + Write + CloseSocket>(assoc: &ServerAssociation<S>, sop_class_uid: &str) -> Option<(u8, String)> {
    use dicom_ul::pdu::PresentationContextResultReason;
    assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class_uid && pc.reason == PresentationContextResultReason::Acceptance)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
}

fn receive_cstore_rsp<S>(assoc: &mut ServerAssociation<S>) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let mut cmd_bytes: Vec<u8> = Vec::new();
    let mut cmd_complete = false;
    loop {
        if cmd_complete {
            return Ok(DimseCommand::parse(&cmd_bytes)?.status);
        }
        let pdu = assoc.receive()
            .map_err(|e| anyhow!("PDU receive error waiting for C-STORE-RSP: {}", e))?;
        match pdu {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Command {
                        cmd_bytes.extend_from_slice(&pdv.data);
                        if pdv.is_last { cmd_complete = true; }
                    }
                }
            }
            other => return Err(anyhow!("Unexpected PDU waiting for C-STORE-RSP: {:?}", other)),
        }
    }
}

pub fn reject_connection(mut socket: TcpStream) {
    let peer = socket.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "unknown".to_string());
    let rj = AssociationRJ {
        result: AssociationRJResult::Transient,
        source: AssociationRJSource::ServiceProviderPresentation(
            AssociationRJServiceProviderPresentationReason::LocalLimitExceeded,
        ),
    };
    if let Err(e) = write_pdu(&mut socket, &Pdu::AssociationRJ(rj)) {
        warn!(peer = %peer, error = %e, "Failed to send A-ASSOCIATE-RJ");
    } else {
        info!(peer = %peer, "Association rejected: local limit exceeded");
    }
}

fn send_command<S>(assoc: &mut ServerAssociation<S>, ctx_id: u8, data: Vec<u8>) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Command,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send command PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent command PDV");
    Ok(())
}

fn send_data<S>(assoc: &mut ServerAssociation<S>, ctx_id: u8, data: Vec<u8>) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let bytes = data.len();
    assoc.send(&Pdu::PData { data: vec![PDataValue {
        presentation_context_id: ctx_id, value_type: PDataValueType::Data,
        is_last: true, data,
    }] }).map_err(|e| anyhow!("Failed to send data PDV: {}", e))?;
    debug!(ctx_id, bytes, "Sent data PDV");
    Ok(())
}

fn send_data_chunked<S>(
    assoc: &mut ServerAssociation<S>,
    ctx_id: u8,
    data: Vec<u8>,
    max_pdu_length: usize,
) -> Result<()>
where
    S: Read + Write + CloseSocket,
    ServerAssociation<S>: SyncAssociation<S>,
{
    let chunk_size = max_pdu_length.saturating_sub(12).max(512);
    let total = data.len();
    if total == 0 {
        return send_data(assoc, ctx_id, vec![]);
    }
    let mut offset = 0usize;
    while offset < total {
        let end = (offset + chunk_size).min(total);
        let is_last = end == total;
        let chunk = data[offset..end].to_vec();
        offset = end;
        assoc.send(&Pdu::PData { data: vec![PDataValue {
            presentation_context_id: ctx_id, value_type: PDataValueType::Data,
            is_last, data: chunk,
        }] }).map_err(|e| anyhow!("Failed to send data PDV chunk: {}", e))?;
    }
    debug!(ctx_id, total_bytes = total, "Sent chunked data PDVs");
    Ok(())
}

fn decode_dataset(data: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
    let cursor = std::io::Cursor::new(data);
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => InMemDicomObject::read_dataset_with_ts(cursor, ts)
            .map_err(|e| anyhow!("Failed to decode dataset (TS={}): {}", ts_uid, e)),
        None => {
            warn!(ts_uid, "Unknown TS; falling back to Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            InMemDicomObject::read_dataset_with_ts(cursor, fallback)
                .map_err(|e| anyhow!("Failed to decode dataset (fallback TS): {}", e))
        }
    }
}

fn encode_dataset(obj: &InMemDicomObject, ts_uid: &str) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    match TransferSyntaxRegistry.get(ts_uid) {
        Some(ts) => obj.write_dataset_with_ts(&mut buf, ts)
            .map_err(|e| anyhow!("Failed to encode dataset (TS={}): {}", ts_uid, e))?,
        None => {
            warn!(ts_uid, "Unknown TS; encoding with Explicit VR LE");
            let fallback = TransferSyntaxRegistry.get(EXPLICIT_VR_LE)
                .ok_or_else(|| anyhow!("Explicit VR LE TS not in registry"))?;
            obj.write_dataset_with_ts(&mut buf, fallback)
                .map_err(|e| anyhow!("Failed to encode dataset (fallback TS): {}", e))?;
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use dicom_object::InMemDicomObject;
    use dicom_ul::ClientAssociationOptions;
    use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};

    use crate::backend::{Backend, InstanceData};
    use crate::config::Config;
    use crate::dimse::{
        DimseCommand,
        STATUS_SUCCESS,
        STUDY_ROOT_FIND,
    };
    use crate::dimse::scu::cfind::{execute_cfind, find_study_root_pc};
    use crate::dimse::scu::cget::{execute_cget, find_study_root_get_pc};
    use crate::dimse::scu::client::{
        establish_association, establish_association_cget, establish_association_echo,
        establish_association_cstore, IMPLICIT_VR_LE, STUDY_ROOT_MOVE,
    };
    use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
    use crate::dimse::scu::echo::execute_cecho;
    use crate::dimse::scu::encode::{
        build_c_move_rq, encode_identifier_dataset, encode_str, encode_uid,
        parse_c_store_rq_command, build_c_store_rsp,
    };
    use crate::tui::state::{BrokerConfig, BrokerState};
    use crate::config::{DimseClientConfig, MoveDestinationConfig, RetrieveMethod};
    use dicom_ul::association::server::ServerAssociationOptions;

    use super::handle_connection;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn test_backend(
        echo_ok: bool,
        find_result: Vec<InMemDicomObject>,
        find_fail: bool,
        retrieve_result: Vec<InstanceData>,
    ) -> (Backend, Arc<Mutex<Vec<InstanceData>>>) {
        let store_calls = Arc::new(Mutex::new(Vec::new()));
        let backend = Backend::Test {
            echo_ok,
            find_result: Arc::new(Mutex::new(find_result)),
            find_fail,
            retrieve_result: Arc::new(Mutex::new(retrieve_result)),
            store_calls: Arc::clone(&store_calls),
        };
        (backend, store_calls)
    }

    fn test_config() -> Config {
        toml::from_str("").expect("empty TOML → default Config")
    }

    fn test_broker() -> Arc<BrokerState> {
        BrokerState::new(BrokerConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            frontend_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
        })
    }

    fn scu_cfg(port: u16) -> DimseClientConfig {
        DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "TEST-SCU".to_string(),
            called_ae_title: "BROKER".to_string(),
            max_connections: 1,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
        }
    }

    // ── C-ECHO ───────────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn cecho_handler_responds_success() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let scu = std::thread::spawn(move || {
            let mut assoc = establish_association_echo(&scu_cfg(addr.port()), None).unwrap();
            execute_cecho(&mut assoc, 1).unwrap(); // asserts STATUS_SUCCESS
            assoc.release().unwrap();
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
            .await.unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    // ── C-FIND ───────────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn cfind_handler_sends_pending_then_success() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let scu = std::thread::spawn(move || {
            let mut assoc = establish_association(&scu_cfg(addr.port()), None).unwrap();
            let pc_id = find_study_root_pc(&assoc).unwrap();
            let results = execute_cfind(&mut assoc, pc_id, 1, vec![]).unwrap();
            assert_eq!(results.len(), 2);
            assoc.release().unwrap();
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
            .await.unwrap();
        let (backend, _) = test_backend(
            true,
            vec![InMemDicomObject::new_empty(), InMemDicomObject::new_empty()],
            false,
            vec![],
        );
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cfind_handler_backend_error_sends_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let scu = std::thread::spawn(move || {
            // Connect using raw dicom-ul so we can inspect the response status directly.
            let mut assoc = ClientAssociationOptions::new()
                .calling_ae_title("TEST-SCU")
                .called_ae_title("BROKER")
                .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE])
                .establish(format!("127.0.0.1:{}", addr.port()))
                .unwrap();

            let pc_id = assoc.presentation_contexts()
                .iter()
                .find(|pc| pc.abstract_syntax == STUDY_ROOT_FIND)
                .map(|pc| pc.id)
                .unwrap();

            // Send C-FIND-RQ command + empty identifier
            assoc.send(&Pdu::PData { data: vec![PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Command,
                is_last: true,
                data: crate::dimse::scu::encode::build_c_get_rq(STUDY_ROOT_FIND, 1), // reuse any cmd builder
            }]}).unwrap();
            assoc.send(&Pdu::PData { data: vec![PDataValue {
                presentation_context_id: pc_id,
                value_type: PDataValueType::Data,
                is_last: true,
                data: vec![],
            }]}).unwrap();

            // Receive C-FIND-RSP — expect FAILURE
            let pdu = assoc.receive().unwrap();
            if let Pdu::PData { data } = pdu {
                let cmd_bytes = data.into_iter()
                    .find(|v| v.value_type == PDataValueType::Command)
                    .map(|v| v.data)
                    .unwrap();
                let cmd = DimseCommand::parse(&cmd_bytes).unwrap();
                assert_ne!(cmd.status, STATUS_SUCCESS, "expected non-success status");
            } else {
                panic!("expected PData");
            }

            let _ = assoc.release();
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
            .await.unwrap();
        let (backend, _) = test_backend(true, vec![], true, vec![]); // find_fail = true
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    // ── C-STORE ──────────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn cstore_handler_records_instance() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let scu = std::thread::spawn(move || {
            let sop_class = CT_STORAGE.to_string();
            let ts = IMPLICIT_VR_LE.to_string();
            let mut assoc = establish_association_cstore(
                &scu_cfg(addr.port()),
                &[(sop_class.clone(), ts)],
                None,
            ).unwrap();
            let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
            execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.4.5", vec![0u8; 4], 1, None)
                .unwrap();
            assoc.release().unwrap();
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
            .await.unwrap();
        let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();

        let calls = store_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].sop_instance_uid, "1.2.3.4.5");
        assert_eq!(calls[0].sop_class_uid, CT_STORAGE);
    }

    // ── C-MOVE helpers ───────────────────────────────────────────────────────────

    /// Build a Config containing one named move destination.
    fn config_with_dest(ae: &str, host: &str, port: u16) -> Config {
        let mut cfg = test_config();
        cfg.move_destinations = vec![MoveDestinationConfig {
            ae_title: ae.to_string(),
            host: Some(host.to_string()),
            port: Some(port),
            send_rs_url: None,
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
        }];
        cfg
    }

    /// Run as a C-MOVE SCU against `scp_port`: send a STUDY-level C-MOVE-RQ for
    /// `study_uid` targeting `dest_aet`, then drain all C-MOVE-RSP responses and
    /// return the terminal status.
    fn run_cmove_scu(scp_port: u16, dest_aet: &str, study_uid: &str) -> u16 {
        let mut assoc = ClientAssociationOptions::new()
            .calling_ae_title("TEST-SCU")
            .called_ae_title("BROKER")
            .with_presentation_context(STUDY_ROOT_MOVE, vec![IMPLICIT_VR_LE])
            .establish(format!("127.0.0.1:{scp_port}"))
            .unwrap();

        let pc_id = assoc.presentation_contexts()
            .iter()
            .find(|pc| pc.abstract_syntax == STUDY_ROOT_MOVE)
            .map(|pc| pc.id)
            .unwrap();

        let id = encode_identifier_dataset(&[
            (0x0008, 0x0052, encode_str("STUDY")),
            (0x0020, 0x000D, encode_uid(study_uid)),
        ]);
        let cmd = build_c_move_rq(STUDY_ROOT_MOVE, dest_aet, 1);

        assoc.send(&Pdu::PData {
            data: vec![
                PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Command, is_last: true, data: cmd },
                PDataValue { presentation_context_id: pc_id, value_type: PDataValueType::Data,    is_last: true, data: id  },
            ],
        }).unwrap();

        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    if let Some(pdv) = data.into_iter().find(|p| p.value_type == PDataValueType::Command && p.is_last) {
                        if let Ok(cmd) = DimseCommand::parse(&pdv.data) {
                            if cmd.status != 0xFF00 && cmd.status != 0xFF01 {
                                let _ = assoc.release();
                                return cmd.status;
                            }
                        }
                    }
                }
                Ok(Pdu::AbortRQ { .. }) | Err(_) => return 0xC000,
                _ => {}
            }
        }
    }

    /// Minimal C-STORE SCP destination: accepts one DICOM association, responds to
    /// every C-STORE-RQ with success, and records the count of received instances.
    /// Returns (port, received_count, thread_handle).
    fn start_cstore_dest() -> (u16, Arc<Mutex<usize>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(Mutex::new(0usize));
        let count_clone = Arc::clone(&count);

        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut opts = ServerAssociationOptions::new()
                .ae_title("DEST-SCP")
                .accept_any()
                .promiscuous(true);
            for &sc in crate::dimse::STORAGE_SOP_CLASSES {
                opts = opts.with_abstract_syntax(sc);
            }
            let mut assoc = opts.establish(stream).unwrap();
            let mut pending_cmd: Vec<u8> = Vec::new();
            let mut pending_pc_id: u8 = 0;
            loop {
                match assoc.receive() {
                    Ok(Pdu::PData { data }) => {
                        for pdv in &data {
                            match pdv.value_type {
                                PDataValueType::Command => {
                                    pending_pc_id = pdv.presentation_context_id;
                                    pending_cmd.extend_from_slice(&pdv.data);
                                    if pdv.is_last {
                                        if let Ok((sop_class, sop_instance, msg_id)) =
                                            parse_c_store_rq_command(&pending_cmd)
                                        {
                                            *count_clone.lock().unwrap() += 1;
                                            let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                            let _ = assoc.send(&Pdu::PData {
                                                data: vec![PDataValue {
                                                    presentation_context_id: pending_pc_id,
                                                    value_type: PDataValueType::Command,
                                                    is_last: true,
                                                    data: rsp,
                                                }],
                                            });
                                        }
                                        pending_cmd.clear();
                                    }
                                }
                                PDataValueType::Data => {} // ignore payload bytes
                            }
                        }
                    }
                    Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                    _ => break,
                }
            }
        });

        (port, count, handle)
    }

    // ── C-MOVE ───────────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn cmove_handler_unknown_destination_sends_failure_rsp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp_port = listener.local_addr().unwrap().port();

        let scu = std::thread::spawn(move || {
            let status = run_cmove_scu(scp_port, "UNKNOWN-AET", "1.2.3.study");
            assert_ne!(status, STATUS_SUCCESS, "unknown destination must not return SUCCESS");
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cmove_handler_empty_retrieve_sends_success_rsp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp_port = listener.local_addr().unwrap().port();

        let scu = std::thread::spawn(move || {
            let status = run_cmove_scu(scp_port, "DEST-SCP", "1.2.3.study");
            assert_eq!(status, STATUS_SUCCESS, "empty retrieve must return SUCCESS");
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        // Dest exists in config but retrieve is empty — broker never connects to it.
        let cfg = config_with_dest("DEST-SCP", "127.0.0.1", 19999);
        handle_connection(stream, &cfg, &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cmove_handler_forwards_instances_to_destination() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp_port = listener.local_addr().unwrap().port();

        let scu = std::thread::spawn(move || {
            let status = run_cmove_scu(scp_port, "DEST-SCP", "1.2.3.study");
            assert_eq!(status, STATUS_SUCCESS);
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let instances = vec![
            InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.100".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), bytes: vec![] },
            InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.101".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), bytes: vec![] },
        ];
        let (backend, _) = test_backend(true, vec![], false, instances);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        let cfg = config_with_dest("DEST-SCP", "127.0.0.1", dest_port);
        handle_connection(stream, &cfg, &backend, None, guard).await.unwrap();

        scu.join().unwrap();
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 2, "destination must receive both instances");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cmove_handler_ret_routing_forwards_to_peer() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest();
        let dest_aet = format!("RET{dest_port}");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp_port = listener.local_addr().unwrap().port();

        let scu = std::thread::spawn(move || {
            let status = run_cmove_scu(scp_port, &dest_aet, "1.2.3.study");
            assert_eq!(status, STATUS_SUCCESS);
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let instances = vec![
            InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.200".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), bytes: vec![] },
        ];
        let (backend, _) = test_backend(true, vec![], false, instances);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();

        scu.join().unwrap();
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 1, "destination must receive the instance via RET routing");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cmove_handler_missing_dimse_host_sends_failure_rsp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let scp_port = listener.local_addr().unwrap().port();

        let scu = std::thread::spawn(move || {
            let status = run_cmove_scu(scp_port, "CLOUD-ONLY", "1.2.3.study");
            assert_ne!(status, STATUS_SUCCESS, "destination with no DIMSE host must not return SUCCESS");
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
        let instances = vec![
            InstanceData { sop_class_uid: CT_STORAGE.to_string(), sop_instance_uid: "1.2.3.4.300".to_string(), transfer_syntax: IMPLICIT_VR_LE.to_string(), bytes: vec![] },
        ];
        let (backend, _) = test_backend(true, vec![], false, instances);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        let mut cfg = test_config();
        cfg.move_destinations = vec![MoveDestinationConfig {
            ae_title: "CLOUD-ONLY".to_string(),
            host: None,
            port: None,
            send_rs_url: Some("https://cloud.example.org/stow".to_string()),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
        }];
        handle_connection(stream, &cfg, &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }

    // ── C-GET ────────────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn cget_handler_sends_cstore_sub_operations() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let scu = std::thread::spawn(move || {
            let mut assoc = establish_association_cget(&scu_cfg(addr.port()), None).unwrap();
            let pc_id = find_study_root_get_pc(&assoc).unwrap();
            // Identifier: STUDY level with a StudyInstanceUID
            let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
                (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
                (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
            ]);
            let results = execute_cget(&mut assoc, pc_id, 1, id).unwrap();
            assert_eq!(results.len(), 2);
            assoc.release().unwrap();
        });

        let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
            .await.unwrap();
        let instances = vec![
            InstanceData {
                sop_class_uid: CT_STORAGE.to_string(),
                sop_instance_uid: "1.2.3.4.100".to_string(),
                transfer_syntax: IMPLICIT_VR_LE.to_string(),
                bytes: vec![], // empty dataset — handler passes raw bytes when TS matches
            },
            InstanceData {
                sop_class_uid: CT_STORAGE.to_string(),
                sop_instance_uid: "1.2.3.4.101".to_string(),
                transfer_syntax: IMPLICIT_VR_LE.to_string(),
                bytes: vec![],
            },
        ];
        let (backend, _) = test_backend(true, vec![], false, instances);
        let broker = test_broker();
        let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
        handle_connection(stream, &test_config(), &backend, None, guard).await.unwrap();
        scu.join().unwrap();
    }
}
