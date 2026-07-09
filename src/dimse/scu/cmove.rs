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
//! The PACS responds to a C-MOVE-RQ by opening a **new** TCP connection back
//! to the caller and sending C-STORE-RQ sub-operations there.  This module
//! handles that by:
//!   1. Binding an ephemeral C-STORE SCP listener on `0.0.0.0:<move_port>`
//!      **before** sending the C-MOVE-RQ (so the PACS can connect immediately).
//!   2. Sending the C-MOVE-RQ on the already-established association.
//!   3. Processing C-MOVE-RSP messages until the final (non-pending) status.
//!   4. Collecting all instances delivered by the SCP thread and returning them.
//!
//! **This module is fully synchronous** — callers must run it inside
//! `tokio::task::spawn_blocking`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use dicom_ul::{
    association::{
        server::{ServerAssociation, ServerAssociationOptions},
        CloseSocket,
    },
    pdu::{PDataValue, PDataValueType, Pdu},
    ClientAssociation,
};
use tracing::{debug, warn};

use super::{
    client::STUDY_ROOT_MOVE,
    cget::CGetResult,
    encode::{build_c_move_rq, parse_command_field, parse_command_response, parse_c_store_rq_command, build_c_store_rsp},
};
use crate::error::{GatewayError, Result};

// ─── Public API ───────────────────────────────────────────────────────────────

/// Execute a Study Root C-MOVE and return all received DICOM instances.
///
/// `assoc` must already be established with Study Root C-MOVE negotiated.
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset containing
/// QueryRetrieveLevel and the relevant UID(s).
/// `move_aet` is the AE title the local SCP listener registers under — this is
/// sent as the MoveDestination in the C-MOVE-RQ so the PACS knows where to push
/// the instances.
/// `move_port` is the TCP port the local SCP listener binds to.
pub fn execute_cmove<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
    move_aet: &str,
    move_port: u16,
) -> Result<Vec<CGetResult>> {
    // ── 1. Bind listener BEFORE sending C-MOVE-RQ ─────────────────────────────
    let listener = std::net::TcpListener::bind(format!("0.0.0.0:{move_port}"))
        .map_err(|e| GatewayError::Dimse(format!("C-MOVE: bind port {move_port}: {e}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| GatewayError::Dimse(format!("C-MOVE: set nonblocking: {e}")))?;

    debug!(port = move_port, aet = move_aet, "C-MOVE SCP listener bound");

    // ── 2. Spawn SCP thread ────────────────────────────────────────────────────
    let (result_tx, result_rx) = std::sync::mpsc::channel::<std::result::Result<CGetResult, String>>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let aet = move_aet.to_owned();

    let scp_handle = std::thread::spawn(move || {
        run_cmove_scp(listener, aet, result_tx, done_rx);
    });

    // ── 3. Send C-MOVE-RQ ─────────────────────────────────────────────────────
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

    // ── 4. Process C-MOVE-RSP messages ────────────────────────────────────────
    'recv: loop {
        match assoc.receive().map_err(|e| GatewayError::Dimse(e.to_string()))? {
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
                        warn!("C-MOVE completed with warnings (0xB000)");
                        break 'recv;
                    }
                    _ => {
                        warn!(status = format!("0x{status:04X}"), "C-MOVE non-success status");
                        return Err(GatewayError::DimseStatus(status));
                    }
                }
            }
            Pdu::ReleaseRQ => {
                let _ = assoc.send(&Pdu::ReleaseRP);
                break 'recv;
            }
            Pdu::ReleaseRP | Pdu::AbortRQ { .. } => break 'recv,
            _ => {}
        }
    }

    // ── 5. Signal SCP thread and collect results ───────────────────────────────
    // yield once so the SCP thread can finish handling the last connection
    std::thread::yield_now();
    drop(done_tx);

    let mut results: Vec<CGetResult> = Vec::new();
    for received in result_rx {
        match received {
            Ok(r) => results.push(r),
            Err(e) => warn!("C-MOVE SCP: instance error: {e}"),
        }
    }
    scp_handle.join().ok();

    debug!(count = results.len(), "C-MOVE complete");
    Ok(results)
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

// ─── Ephemeral C-STORE SCP ────────────────────────────────────────────────────

/// Accept incoming C-STORE sub-operations from the PACS and forward each
/// received instance (as raw bytes) through `result_tx`.
/// Exits when `done_rx` is disconnected.
fn run_cmove_scp(
    listener: std::net::TcpListener,
    move_aet: String,
    result_tx: std::sync::mpsc::Sender<std::result::Result<CGetResult, String>>,
    done_rx: std::sync::mpsc::Receiver<()>,
) {
    loop {
        match listener.accept() {
            Ok((stream, addr)) => {
                debug!(peer = %addr, "C-MOVE SCP: accepted connection");
                if let Err(e) = stream.set_nonblocking(false) {
                    warn!("C-MOVE SCP: set_blocking failed: {e}");
                    continue;
                }

                let mut scp_opts = ServerAssociationOptions::new()
                    .ae_title(move_aet.as_str())
                    .accept_any()
                    .promiscuous(true);

                for &sc in crate::dimse::STORAGE_SOP_CLASSES {
                    scp_opts = scp_opts.with_abstract_syntax(sc);
                }

                let mut scp_assoc = match scp_opts.establish(stream) {
                    Ok(a) => a,
                    Err(e) => {
                        warn!("C-MOVE SCP: association negotiation failed: {e}");
                        continue;
                    }
                };

                handle_store_association(&mut scp_assoc, &result_tx);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                match done_rx.try_recv() {
                    Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                warn!("C-MOVE SCP: accept error: {e}");
                return;
            }
        }

        match done_rx.try_recv() {
            Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
}

/// Handle one accepted server association: receive all C-STORE-RQ sub-ops,
/// acknowledge each, and forward raw datasets through `result_tx`.
fn handle_store_association(
    assoc: &mut ServerAssociation<TcpStream>,
    result_tx: &std::sync::mpsc::Sender<std::result::Result<CGetResult, String>>,
) {
    loop {
        match assoc.receive() {
            Ok(Pdu::PData { data }) => {
                // Collect command PDV; dataset may follow in the same or subsequent PDUs.
                let mut cmd_pc_id = 0u8;
                let mut cmd_bytes: Vec<u8> = Vec::new();
                let mut dataset_bytes: Vec<u8> = Vec::new();

                for pdv in &data {
                    match pdv.value_type {
                        PDataValueType::Command => {
                            cmd_pc_id = pdv.presentation_context_id;
                            cmd_bytes.extend_from_slice(&pdv.data);
                        }
                        PDataValueType::Data => {
                            dataset_bytes.extend_from_slice(&pdv.data);
                        }
                    }
                }

                if cmd_bytes.is_empty() {
                    continue;
                }

                let cmd_field = match parse_command_field(&cmd_bytes) {
                    Ok(f) => f,
                    Err(e) => { warn!("C-MOVE SCP: command parse error: {e}"); continue; }
                };

                if cmd_field != 0x0001 {
                    // Not a C-STORE-RQ; ignore.
                    continue;
                }

                let (sop_class, sop_instance, store_msg_id) = match parse_c_store_rq_command(&cmd_bytes) {
                    Ok(t) => t,
                    Err(e) => { warn!("C-MOVE SCP: C-STORE-RQ parse error: {e}"); continue; }
                };

                // If dataset didn't arrive in the same PDU, collect remaining fragments.
                let last_data_pdv_was_last = data.iter().rfind(|p| p.value_type == PDataValueType::Data)
                    .is_some_and(|p| p.is_last);

                if !last_data_pdv_was_last {
                    match collect_data_pdus(assoc) {
                        Ok(more) => dataset_bytes.extend(more),
                        Err(e) => { warn!("C-MOVE SCP: data collect error: {e}"); continue; }
                    }
                }

                let ts_uid = assoc
                    .presentation_contexts()
                    .iter()
                    .find(|pc| pc.id == cmd_pc_id)
                    .map(|pc| pc.transfer_syntax.clone())
                    .unwrap_or_else(|| crate::dimse::IMPLICIT_VR_LE.to_owned());

                debug!(sop_instance = %sop_instance, ts = %ts_uid, "C-MOVE SCP: received instance");
                let _ = result_tx.send(Ok(CGetResult {
                    sop_class_uid: sop_class.clone(),
                    sop_instance_uid: sop_instance.clone(),
                    transfer_syntax_uid: ts_uid,
                    dataset_bytes,
                }));

                // Send C-STORE-RSP success.
                let rsp = build_c_store_rsp(&sop_class, &sop_instance, store_msg_id, 0x0000);
                let _ = assoc.send(&Pdu::PData {
                    data: vec![PDataValue {
                        presentation_context_id: cmd_pc_id,
                        value_type: PDataValueType::Command,
                        is_last: true,
                        data: rsp,
                    }],
                });
            }
            Ok(Pdu::ReleaseRQ) => {
                let _ = assoc.send(&Pdu::ReleaseRP);
                break;
            }
            Ok(Pdu::ReleaseRP) | Ok(Pdu::AbortRQ { .. }) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

/// Collect remaining Data PDVs from a `ServerAssociation` until `is_last = true`.
fn collect_data_pdus(assoc: &mut ServerAssociation<TcpStream>) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    loop {
        match assoc.receive().map_err(|e| std::io::Error::other(e.to_string()))? {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Data {
                        buf.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            return Ok(buf);
                        }
                    }
                }
            }
            _ => return Err(std::io::Error::other("expected P-DATA for dataset fragment")),
        }
    }
}
