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
//! A PACS may open several associations for one C-MOVE; the listener serves
//! them concurrently, each on its own thread, and hands their instances to the
//! consumer one at a time.
//!
//! **This module is fully synchronous** — callers must run it inside
//! `tokio::task::spawn_blocking`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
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
    encode::{build_c_move_rq, parse_command_field, parse_command_response, parse_c_store_rq_command, build_c_store_rsp, parse_failed_suboperations},
};
use crate::error::{GatewayError, Result};

// ─── Public API ───────────────────────────────────────────────────────────────

/// Execute a Study Root C-MOVE, invoking `on_instance` for each instance as
/// it arrives at the ephemeral C-STORE SCP — before that sub-operation is
/// acknowledged, so a slow consumer throttles the PACS via DIMSE flow
/// control. Return `false` from the callback to stop accepting instances
/// (the consumer is gone). The callback runs on the SCP session threads, one
/// call at a time.
///
/// `assoc` must already be established with Study Root C-MOVE negotiated.
/// `identifier_bytes` must be a pre-encoded Implicit VR LE dataset containing
/// QueryRetrieveLevel and the relevant UID(s).
/// `move_aet` is the AE title the local SCP listener registers under — this is
/// sent as the MoveDestination in the C-MOVE-RQ so the PACS knows where to push
/// the instances.
/// `move_port` is the TCP port the local SCP listener binds to.
pub fn execute_cmove_with<S, F>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
    move_aet: &str,
    move_port: u16,
    mut on_instance: F,
) -> Result<u16>
where
    S: Read + Write + CloseSocket,
    F: FnMut(CGetResult) -> bool + Send,
{
    // ── 1. Bind listener BEFORE sending C-MOVE-RQ ─────────────────────────────
    let listener = std::net::TcpListener::bind(format!("0.0.0.0:{move_port}"))
        .map_err(|e| GatewayError::Dimse(format!("C-MOVE: bind port {move_port}: {e}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| GatewayError::Dimse(format!("C-MOVE: set nonblocking: {e}")))?;

    debug!(port = move_port, aet = move_aet, "C-MOVE SCP listener bound");

    // ── 2. Spawn SCP thread (scoped: the visitor may borrow caller state) ─────
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let aet = move_aet.to_owned();

    let mut loop_result: Result<u16> = Ok(0);
    std::thread::scope(|scope| {
        let scp_handle = scope.spawn(move || {
            run_cmove_scp(listener, aet, &mut on_instance, done_rx);
        });

        // Must not early-return inside the scope: always signal the SCP
        // thread and join it, whatever the RSP loop's outcome.
        loop_result = drive_cmove_rsp_loop(assoc, pc_id, message_id, identifier_bytes, move_aet);

        // yield once so the SCP thread can finish handling the last connection
        std::thread::yield_now();
        drop(done_tx);
        let _ = scp_handle.join();
    });

    debug!("C-MOVE complete");
    loop_result
}

/// Send the C-MOVE-RQ and drain C-MOVE-RSP messages until a terminal status.
/// Returns the failed sub-operations the PACS reports with a warning (0xB000).
fn drive_cmove_rsp_loop<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    message_id: u16,
    identifier_bytes: Vec<u8>,
    move_aet: &str,
) -> Result<u16> {
    let mut failed: u16 = 0;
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
            Pdu::ReleaseRQ => {
                let _ = assoc.send(&Pdu::ReleaseRP);
                break 'recv;
            }
            Pdu::ReleaseRP | Pdu::AbortRQ { .. } => break 'recv,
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

// ─── Ephemeral C-STORE SCP ────────────────────────────────────────────────────

/// Most sub-operation associations served at once. One arriving beyond it
/// waits in the TCP backlog until a session ends.
const MAX_SESSIONS: usize = 16;

/// The consumer of received instances, shared by the sessions.
type Visitor<'a> = Mutex<&'a mut (dyn FnMut(CGetResult) -> bool + Send)>;

/// Accept incoming C-STORE sub-operations from the PACS and forward each
/// received instance (as raw bytes) to `on_instance`.
///
/// A PACS may deliver over several associations at once; each is served on a
/// thread of its own. `on_instance` runs under a lock, so a slow consumer
/// still throttles every sender through the timing of its C-STORE-RSPs.
/// Stops accepting when `done_rx` is disconnected or `on_instance` returns
/// `false`, and returns once every session has ended.
fn run_cmove_scp(
    listener: std::net::TcpListener,
    move_aet: String,
    on_instance: &mut (dyn FnMut(CGetResult) -> bool + Send),
    done_rx: std::sync::mpsc::Receiver<()>,
) {
    let on_instance: Visitor<'_> = Mutex::new(on_instance);
    let stop = AtomicBool::new(false);
    let sessions = AtomicUsize::new(0);
    let (on_instance, stop, sessions, move_aet) = (&on_instance, &stop, &sessions, move_aet.as_str());

    // The scope joins the sessions still running, so no instance is lost.
    std::thread::scope(|scope| loop {
        match done_rx.try_recv() {
            Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if stop.load(Ordering::Relaxed) {
            return; // consumer gone — stop accepting sub-operations
        }
        if sessions.load(Ordering::Acquire) >= MAX_SESSIONS {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        match listener.accept() {
            Ok((stream, addr)) => {
                debug!(peer = %addr, "C-MOVE SCP: accepted connection");
                if let Err(e) = stream.set_nonblocking(false) {
                    warn!("C-MOVE SCP: set_blocking failed: {e}");
                    continue;
                }
                crate::dimse::disable_nagle(&stream);
                sessions.fetch_add(1, Ordering::AcqRel);
                scope.spawn(move || {
                    serve_session(stream, move_aet, on_instance, stop);
                    sessions.fetch_sub(1, Ordering::AcqRel);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                warn!("C-MOVE SCP: accept error: {e}");
                return;
            }
        }
    });
}

/// Negotiate one sub-operation association and serve it.
fn serve_session(stream: TcpStream, move_aet: &str, on_instance: &Visitor<'_>, stop: &AtomicBool) {
    let mut scp_opts = ServerAssociationOptions::new()
        .ae_title(move_aet)
        .accept_any()
        .promiscuous(true);

    for &sc in crate::dimse::STORAGE_SOP_CLASSES {
        scp_opts = scp_opts.with_abstract_syntax(sc);
    }

    let mut scp_assoc = match scp_opts.establish(stream) {
        Ok(a) => a,
        Err(e) => {
            warn!("C-MOVE SCP: association negotiation failed: {e}");
            return;
        }
    };

    if !handle_store_association(&mut scp_assoc, on_instance, stop) {
        stop.store(true, Ordering::Relaxed);
    }
}

/// Handle one accepted server association: receive all C-STORE-RQ sub-ops,
/// forward each raw dataset to `on_instance`, then acknowledge it.
/// Returns `false` when `on_instance` asked to stop, or another session saw
/// it do so.
fn handle_store_association(
    assoc: &mut ServerAssociation<TcpStream>,
    on_instance: &Visitor<'_>,
    stop: &AtomicBool,
) -> bool {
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

                if !last_data_pdv_was_last
                    && let Err(e) = collect_data_pdus(assoc, &mut dataset_bytes)
                {
                    warn!("C-MOVE SCP: data collect error: {e}");
                    continue;
                }

                let ts_uid = assoc
                    .presentation_contexts()
                    .iter()
                    .find(|pc| pc.id == cmd_pc_id)
                    .map(|pc| pc.transfer_syntax.clone())
                    .unwrap_or_else(|| crate::dimse::IMPLICIT_VR_LE.to_owned());

                debug!(sop_instance = %sop_instance, ts = %ts_uid, "C-MOVE SCP: received instance");
                let accepted = {
                    let mut on_instance = on_instance.lock().unwrap_or_else(PoisonError::into_inner);
                    // Checked under the lock: once one session saw the
                    // consumer go, no other hands it anything more.
                    !stop.load(Ordering::Relaxed)
                        && on_instance(CGetResult {
                            sop_class_uid: sop_class.clone(),
                            sop_instance_uid: sop_instance.clone(),
                            transfer_syntax_uid: ts_uid,
                            dataset_bytes,
                        })
                };
                if !accepted {
                    return false; // consumer gone; drop the association
                }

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
    true
}

/// Append the remaining Data PDVs from a `ServerAssociation` to `buf` until
/// `is_last = true`.
///
/// Appending to the caller's buffer, rather than returning a second one to be
/// copied in, keeps a large instance in memory once while it arrives.
fn collect_data_pdus(assoc: &mut ServerAssociation<TcpStream>, buf: &mut Vec<u8>) -> std::io::Result<()> {
    loop {
        match assoc.receive().map_err(|e| std::io::Error::other(e.to_string()))? {
            Pdu::PData { data } => {
                for pdv in data {
                    if pdv.value_type == PDataValueType::Data {
                        buf.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            return Ok(());
                        }
                    }
                }
            }
            _ => return Err(std::io::Error::other("expected P-DATA for dataset fragment")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scu::client::{establish_association_cstore, IMPLICIT_VR_LE, VERBATIM_ALTERNATIVES};
    use crate::dimse::scu::cstore::execute_cstore;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn pacs_cfg(port: u16) -> DimseClientConfig {
        DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "PACS".to_string(),
            called_ae_title: "MOVE-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            retrieve_method: RetrieveMethod::CGet,
            move_aet: None,
            move_port: None,
            extra_sop_classes: Vec::new(),
        }
    }

    /// Open a sub-operation association as the PACS would, and store `sop` on it.
    fn open_and_store(port: u16, sop: &str) -> ClientAssociation<TcpStream> {
        let pairs = [(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc = establish_association_cstore(&pacs_cfg(port), &pairs, VERBATIM_ALTERNATIVES, None).expect("association");
        let pc_id = assoc.presentation_contexts()[0].id;
        execute_cstore(&mut assoc, pc_id, CT_STORAGE, sop, bytes::Bytes::from_static(&[0; 16]), 1, None)
            .expect("C-STORE");
        assoc
    }

    /// A PACS delivering over two associations at once gets both served: the
    /// second is not held back until the first is released.
    #[test]
    fn concurrent_sub_operation_associations_are_served_at_once() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let mut received = Vec::new();
        let mut on_instance = |r: CGetResult| {
            received.push(r.sop_instance_uid.trim_end_matches('\0').to_string());
            true
        };

        std::thread::scope(|s| {
            s.spawn(|| run_cmove_scp(listener, "MOVE-SCP".to_string(), &mut on_instance, done_rx));

            let first = open_and_store(port, "1.2.3.1");
            let (second_tx, second_rx) = mpsc::channel();
            s.spawn(move || {
                let second = open_and_store(port, "1.2.3.2");
                second_tx.send(()).unwrap();
                second.release().expect("second release");
            });
            second_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the second association waited for the first to be released");
            first.release().expect("first release");
            drop(done_tx);
        });

        received.sort();
        assert_eq!(received, ["1.2.3.1", "1.2.3.2"]);
    }
}
