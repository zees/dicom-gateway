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
//! The one C-STORE listener a DIMSE backend's C-MOVE sub-operations arrive at.
//!
//! A PACS answers a C-MOVE-RQ by opening new connections back to the gateway and
//! sending C-STORE-RQ sub-operations there. Binding that listener per retrieve
//! meant the second concurrent retrieve failed its bind with `EADDRINUSE`, so
//! the backend binds one at startup and every move registers with it for as long
//! as it is in flight.
//!
//! An instance is routed by Move Originator Message ID (0000,1031), which the
//! PACS copies from the C-MOVE-RQ it is answering. That element is type 3: when
//! it is missing and exactly one move is in flight, that move gets the instance;
//! with several in flight there is nothing to go by, so the sub-operation is
//! refused rather than delivered into another requester's response.
//!
//! **Fully synchronous**: an accept thread and one thread per sub-operation
//! association, none of them on the Tokio runtime.

use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use dicom_ul::{
    association::server::{ServerAssociation, ServerAssociationOptions},
    pdu::{PDataValue, PDataValueType, Pdu},
};
use tracing::{debug, info, warn};

use super::cget::CGetResult;
use super::encode::{build_c_store_rsp, parse_c_store_rq_command, parse_command_field};
use crate::error::{GatewayError, Result};
use crate::perf::DimseDriver;

/// Most sub-operation associations served at once, across every move in flight.
/// One arriving beyond it waits in the TCP backlog until a session ends.
const MAX_SESSIONS: usize = 16;

/// A sub-operation the listener will not take: PS3.4 "Refused: Out of
/// Resources". A PACS reports it as a failed sub-operation of the move.
const STATUS_REFUSED: u16 = 0xA700;

/// C-STORE-RQ.
const C_STORE_RQ: u16 = 0x0001;

/// How long the accept loop pauses after an accept error, so a transient one —
/// the process out of file descriptors — does not spin the thread and does not
/// take the listener down for the rest of the process's life either.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

// ── Sessions ──────────────────────────────────────────────────────────────────

/// The sub-operation sessions running now. The accept loop waits on the condvar
/// while the listener is full, and a session notifies it on the way out — a
/// PACS that opens an association per sub-operation would otherwise pay a poll
/// interval for each one.
#[derive(Default)]
struct Sessions {
    running: Mutex<usize>,
    freed: Condvar,
}

impl Sessions {
    /// Claim a slot, waiting for one while the listener is full.
    fn claim(&self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= MAX_SESSIONS {
            running = self.freed.wait(running).unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
    }

    fn release(&self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        *running = running.saturating_sub(1);
        drop(running);
        self.freed.notify_one();
    }
}

// ── Deliveries ────────────────────────────────────────────────────────────────

/// One instance for a move, with the channel its C-STORE-RSP waits on: the
/// sub-operation is answered only once the consumer has taken the instance, so
/// a slow consumer throttles the PACS through DIMSE flow control.
struct Delivery {
    instance: CGetResult,
    accepted: Sender<bool>,
}

/// A move in flight, as the listener holds it.
struct MoveSlot {
    deliveries: Sender<Delivery>,
    /// Whose phases and bytes an instance for this move belongs to. The
    /// listener serves every move on shared threads, so it cannot know until
    /// the C-STORE-RQ is parsed.
    driver: DimseDriver,
}

/// What the listener needs to hand one instance over, taken out of the moves
/// lock so nothing blocks behind another move's consumer.
struct Route {
    deliveries: Sender<Delivery>,
    driver: DimseDriver,
}

/// The moves in flight and the Message IDs handed out so far.
#[derive(Default)]
struct Moves {
    slots: HashMap<u16, MoveSlot>,
    next_id: u16,
}

// ── The listener ──────────────────────────────────────────────────────────────

pub struct CMoveListener {
    /// The AE title a move names as its Move Destination.
    aet: String,
    port: u16,
    max_pdu_length: u32,
    moves: Mutex<Moves>,
    sessions: Sessions,
    /// Sub-operations refused because the PACS named no move and more than one
    /// was in flight. A move counts the ones refused while it ran as failed
    /// sub-operations of its own: it cannot know they were not its.
    unattributed: AtomicU64,
}

impl CMoveListener {
    /// Bind the listener and start serving, for the process's life.
    ///
    /// Done at backend construction, so a port already in use is a startup
    /// error with a clear message instead of a retrieve that fails hours later.
    pub fn bind(aet: &str, port: u16, max_pdu_length: u32) -> Result<Arc<Self>> {
        let listener = TcpListener::bind(format!("0.0.0.0:{port}"))
            .map_err(|e| GatewayError::Dimse(format!(
                "C-MOVE sub-operation listener: cannot bind 0.0.0.0:{port}: {e}"
            )))?;
        // Port 0 asks the OS for a free one, which the tests use; the
        // configured port is otherwise what comes back.
        let port = listener.local_addr().map(|addr| addr.port()).unwrap_or(port);
        let this = Arc::new(Self {
            aet: aet.to_string(),
            port,
            max_pdu_length,
            moves: Mutex::new(Moves::default()),
            sessions: Sessions::default(),
            unattributed: AtomicU64::new(0),
        });
        let serving = Arc::clone(&this);
        std::thread::Builder::new()
            .name(format!("cmove-scp-{port}"))
            .spawn(move || serving.accept_loop(listener))
            .map_err(|e| GatewayError::Dimse(format!(
                "C-MOVE sub-operation listener: cannot start its thread: {e}"
            )))?;
        info!(port, aet, max_pdu_length, "C-MOVE sub-operation listener bound");
        Ok(this)
    }

    /// The port sub-operations arrive on: the configured one, or the one the OS
    /// picked when it was 0.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Register a move about to be sent. Its ticket carries the Message ID to
    /// put in the C-MOVE-RQ and receives the instances the PACS sends back for
    /// it; dropping it unregisters the move.
    pub fn register(self: &Arc<Self>) -> MoveTicket {
        let (deliveries, instances) = mpsc::channel();
        let driver = crate::perf::dimse::current();
        let message_id = {
            let mut moves = self.lock_moves();
            // Unique among the moves in flight. Message ID 0 is legal but
            // indistinguishable from a PACS that sends the element empty.
            let message_id = loop {
                moves.next_id = moves.next_id.wrapping_add(1).max(1);
                if !moves.slots.contains_key(&moves.next_id) {
                    break moves.next_id;
                }
            };
            moves.slots.insert(message_id, MoveSlot { deliveries, driver });
            message_id
        };
        debug!(message_id, "C-MOVE registered with the sub-operation listener");
        MoveTicket {
            listener: Arc::clone(self),
            message_id,
            instances: Mutex::new(instances),
            unattributed_before: self.unattributed.load(Ordering::Relaxed),
        }
    }

    fn unregister(&self, message_id: u16) {
        self.lock_moves().slots.remove(&message_id);
    }

    fn lock_moves(&self) -> std::sync::MutexGuard<'_, Moves> {
        self.moves.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where an instance goes: the move whose Message ID the PACS named, or the
    /// only move in flight when it named none. `None` refuses the
    /// sub-operation, which is what keeps one requester's instances out of
    /// another's response.
    fn route(&self, originator: Option<u16>, peer: &str) -> Option<Route> {
        let moves = self.lock_moves();
        let slot = match originator {
            Some(id) => {
                let slot = moves.slots.get(&id);
                if slot.is_none() {
                    warn!(message_id = id, peer,
                          "C-MOVE listener: an instance for a move that is no longer in flight");
                }
                slot
            }
            None if moves.slots.len() == 1 => {
                debug!(peer, "C-MOVE listener: no Move Originator Message ID; \
                              attributing to the one move in flight");
                moves.slots.values().next()
            }
            None => {
                self.unattributed.fetch_add(1, Ordering::Relaxed);
                warn!(peer, moves = moves.slots.len(),
                      "C-MOVE listener: the PACS sent no Move Originator Message ID (0000,1031) \
                       with several moves in flight; refusing the sub-operation rather than \
                       guessing whose it is");
                None
            }
        };
        slot.map(|slot| Route {
            deliveries: slot.deliveries.clone(),
            driver: slot.driver.clone(),
        })
    }

    fn accept_loop(self: Arc<Self>, listener: TcpListener) {
        loop {
            self.sessions.claim();
            match listener.accept() {
                Ok((stream, addr)) => {
                    debug!(peer = %addr, "C-MOVE listener: accepted connection");
                    crate::dimse::disable_nagle(&stream);
                    let this = Arc::clone(&self);
                    let spawned = std::thread::Builder::new()
                        .name("cmove-suboperation".to_string())
                        .spawn(move || {
                            this.serve_session(stream, &addr.to_string());
                            this.sessions.release();
                        });
                    if let Err(e) = spawned {
                        self.sessions.release();
                        warn!("C-MOVE listener: cannot start a session thread: {e}");
                    }
                }
                Err(e) => {
                    self.sessions.release();
                    warn!("C-MOVE listener: accept error: {e}");
                    std::thread::sleep(ACCEPT_ERROR_PAUSE);
                }
            }
        }
    }

    /// Negotiate one sub-operation association and serve every C-STORE on it.
    fn serve_session(&self, stream: TcpStream, peer: &str) {
        let mut opts = ServerAssociationOptions::new()
            .ae_title(self.aet.as_str())
            .accept_any()
            .promiscuous(true)
            .max_pdu_length(self.max_pdu_length);
        for &sc in crate::dimse::STORAGE_SOP_CLASSES {
            opts = opts.with_abstract_syntax(sc);
        }
        match opts.establish(stream) {
            Ok(mut assoc) => self.handle_store_association(&mut assoc, peer),
            Err(e) => warn!(peer, "C-MOVE listener: association negotiation failed: {e}"),
        }
    }

    /// Receive C-STORE-RQ sub-operations, route each instance to its move, and
    /// answer once the move's consumer has taken it.
    fn handle_store_association(&self, assoc: &mut ServerAssociation<TcpStream>, peer: &str) {
        loop {
            // From here until the dataset is complete is bandwidth from the
            // PACS, for whichever move the instance turns out to belong to.
            let started = Instant::now();
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    let mut cmd_pc_id = 0u8;
                    let mut cmd_bytes: Vec<u8> = Vec::new();
                    let mut dataset_bytes: Vec<u8> = Vec::new();
                    for pdv in &data {
                        match pdv.value_type {
                            PDataValueType::Command => {
                                cmd_pc_id = pdv.presentation_context_id;
                                cmd_bytes.extend_from_slice(&pdv.data);
                            }
                            PDataValueType::Data => dataset_bytes.extend_from_slice(&pdv.data),
                        }
                    }
                    if cmd_bytes.is_empty() {
                        continue;
                    }
                    match parse_command_field(&cmd_bytes) {
                        Ok(C_STORE_RQ) => {}
                        Ok(_) => continue, // not a C-STORE-RQ; ignore
                        Err(e) => {
                            warn!(peer, "C-MOVE listener: command parse error: {e}");
                            continue;
                        }
                    }
                    let (sop_class, sop_instance, store_msg_id, originator) =
                        match parse_c_store_rq_command(&cmd_bytes) {
                            Ok(parsed) => parsed,
                            Err(e) => {
                                warn!(peer, "C-MOVE listener: C-STORE-RQ parse error: {e}");
                                continue;
                            }
                        };

                    // The dataset may continue in later PDUs.
                    let last_was_last = data
                        .iter()
                        .rfind(|p| p.value_type == PDataValueType::Data)
                        .is_some_and(|p| p.is_last);
                    if !last_was_last
                        && let Err(e) = collect_data_pdus(assoc, &mut dataset_bytes)
                    {
                        warn!(peer, "C-MOVE listener: data collect error: {e}");
                        continue;
                    }

                    let ts_uid = assoc
                        .presentation_contexts()
                        .iter()
                        .find(|pc| pc.id == cmd_pc_id)
                        .map(|pc| pc.transfer_syntax.clone())
                        .unwrap_or_else(|| crate::dimse::IMPLICIT_VR_LE.to_owned());
                    debug!(sop_instance = %sop_instance, ts = %ts_uid, originator,
                           "C-MOVE listener: received instance");

                    let bytes = dataset_bytes.len();
                    let route = self.route(originator, peer);
                    let taken = match &route {
                        Some(route) => {
                            route.driver.streamed(started);
                            route.driver.received(bytes);
                            deliver(route, CGetResult {
                                sop_class_uid: sop_class.clone(),
                                sop_instance_uid: sop_instance.clone(),
                                transfer_syntax_uid: ts_uid,
                                dataset_bytes,
                            })
                        }
                        None => false,
                    };

                    let status = if taken { 0x0000 } else { STATUS_REFUSED };
                    let rsp = build_c_store_rsp(&sop_class, &sop_instance, store_msg_id, status);
                    let _ = assoc.send(&Pdu::PData {
                        data: vec![PDataValue {
                            presentation_context_id: cmd_pc_id,
                            value_type: PDataValueType::Command,
                            is_last: true,
                            data: rsp,
                        }],
                    });
                    // A move whose consumer is gone has nothing more to receive;
                    // an unattributable instance says nothing about the next one.
                    if !taken && route.is_some() {
                        debug!(peer, "C-MOVE listener: the move's consumer is gone; dropping the association");
                        return;
                    }
                }
                Ok(Pdu::ReleaseRQ) => {
                    let _ = assoc.send(&Pdu::ReleaseRP);
                    return;
                }
                Ok(Pdu::ReleaseRP) | Ok(Pdu::AbortRQ { .. }) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }
}

/// Hand one instance to its move and wait for the consumer to take it: what
/// makes the C-STORE-RSP wait for the requester, and so throttles the PACS.
///
/// The moves lock is not held here — a slow consumer must not hold up another
/// move's sub-operations.
fn deliver(route: &Route, instance: CGetResult) -> bool {
    let (accepted, taken) = mpsc::channel();
    if route.deliveries.send(Delivery { instance, accepted }).is_err() {
        return false; // the move has ended
    }
    taken.recv().unwrap_or(false)
}

/// Append the remaining Data PDVs to `buf` until `is_last`.
///
/// Appending to the caller's buffer, rather than returning a second one to be
/// copied in, keeps a large instance in memory once while it arrives.
fn collect_data_pdus(
    assoc: &mut ServerAssociation<TcpStream>,
    buf: &mut Vec<u8>,
) -> std::io::Result<()> {
    loop {
        let received = crate::perf::dimse::receiving(|| assoc.receive());
        match received.map_err(|e| std::io::Error::other(e.to_string()))? {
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

// ── The ticket one move holds ─────────────────────────────────────────────────

/// One move's place in the shared listener: the Message ID to put in its
/// C-MOVE-RQ, and the instances the PACS sends back for it.
pub struct MoveTicket {
    listener: Arc<CMoveListener>,
    message_id: u16,
    /// Behind a mutex so the ticket is `Sync`: the move's response loop and the
    /// thread pumping its instances run at once, and both hold the ticket.
    instances: Mutex<Receiver<Delivery>>,
    unattributed_before: u64,
}

impl MoveTicket {
    /// What goes in the C-MOVE-RQ as its Message ID, and comes back in each
    /// sub-operation's Move Originator Message ID.
    pub fn message_id(&self) -> u16 {
        self.message_id
    }

    /// The AE title to name as the Move Destination.
    pub fn destination_aet(&self) -> &str {
        &self.listener.aet
    }

    /// The port the sub-operations arrive on.
    pub fn port(&self) -> u16 {
        self.listener.port
    }

    /// Hand every instance of this move to `on_instance`, one at a time, until
    /// the move is [finished](Self::finish). Each sub-operation is acknowledged
    /// only once `on_instance` has taken it.
    ///
    /// Return `false` from `on_instance` when the consumer is gone: the
    /// sub-operation is then refused and the listener drops that association.
    pub fn drain(&self, on_instance: &mut dyn FnMut(CGetResult) -> bool) {
        let instances = self.instances.lock().unwrap_or_else(PoisonError::into_inner);
        while let Ok(delivery) = instances.recv() {
            let taken = on_instance(delivery.instance);
            let _ = delivery.accepted.send(taken);
            if !taken {
                return;
            }
        }
    }

    /// The PACS has answered the C-MOVE-RQ, so no more instances are expected.
    /// This is what ends [`Self::drain`].
    pub fn finish(&self) {
        self.listener.unregister(self.message_id);
    }

    /// Sub-operations the listener could not attribute to any move while this
    /// one was in flight. It cannot know they were not this move's, so they
    /// count as failed sub-operations of it — a loud failure rather than a
    /// study quietly short of an instance.
    pub fn unattributed(&self) -> u64 {
        self.listener
            .unattributed
            .load(Ordering::Relaxed)
            .saturating_sub(self.unattributed_before)
    }
}

impl Drop for MoveTicket {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    use super::*;
    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scu::client::{establish_association_cstore, IMPLICIT_VR_LE};
    use crate::dimse::scu::cstore::execute_cstore;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    /// The PACS's side of a sub-operation association.
    fn pacs_cfg(port: u16) -> DimseClientConfig {
        DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "PACS".to_string(),
            called_ae_title: "MOVE-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 0,
            retrieve_associations: 4,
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
            disabled_services: Vec::new(),
            retrieve_cache: false,
            retrieve_cache_max_bytes: 0,
            retrieve_cache_idle_secs: 0,
            retrieve_cache_max_age_secs: 0,
        }
    }

    /// Open a sub-operation association as the PACS would, and store `sop` on
    /// it naming `originator` as the move it answers. The association is
    /// returned still open, as a PACS delivering several instances keeps it.
    fn store_as_pacs(
        port: u16,
        sop: &str,
        originator: Option<u16>,
    ) -> (dicom_ul::ClientAssociation<TcpStream>, Result<()>) {
        let pairs = [(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc =
            establish_association_cstore(&pacs_cfg(port), &pairs, None).expect("association");
        let pc_id = assoc.presentation_contexts()[0].id;
        let stored = execute_cstore(
            &mut assoc,
            pc_id,
            CT_STORAGE,
            sop,
            bytes::Bytes::from_static(&[0; 16]),
            1,
            originator.map(|id| ("PACS", id)),
        );
        (assoc, stored)
    }

    /// Take instances off a ticket on a thread of its own, reporting the SOP
    /// instance UIDs it was handed.
    fn drained<'s>(
        ticket: &'s MoveTicket,
        scope: &'s std::thread::Scope<'s, '_>,
    ) -> Receiver<String> {
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            ticket.drain(&mut |r: CGetResult| {
                tx.send(r.sop_instance_uid.trim_end_matches('\0').to_string()).is_ok()
            })
        });
        rx
    }

    fn one(rx: &Receiver<String>) -> std::result::Result<String, RecvTimeoutError> {
        rx.recv_timeout(Duration::from_secs(10))
    }

    /// Nothing else arrives. Short, because whatever was going to arrive has
    /// already been waited for with [`one`].
    fn nothing_more(rx: &Receiver<String>) -> bool {
        rx.recv_timeout(Duration::from_millis(300)).is_err()
    }

    /// Two moves in flight at once both complete, and each is handed only its
    /// own instances — routed by Move Originator Message ID. Before the shared
    /// listener the second concurrent retrieve failed its bind outright.
    #[test]
    fn two_moves_in_flight_each_receive_only_their_own_instances() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 262_144).expect("bind");
        let port = listener.port();
        let first = listener.register();
        let second = listener.register();
        assert_ne!(first.message_id(), second.message_id());

        std::thread::scope(|scope| {
            let from_first = drained(&first, scope);
            let from_second = drained(&second, scope);

            let (a, stored) = store_as_pacs(port, "1.2.3.1", Some(first.message_id()));
            stored.expect("stored for the first move");
            let (b, stored) = store_as_pacs(port, "1.2.3.2", Some(second.message_id()));
            stored.expect("stored for the second move");

            assert_eq!(one(&from_first).as_deref(), Ok("1.2.3.1"));
            assert_eq!(one(&from_second).as_deref(), Ok("1.2.3.2"));
            assert!(nothing_more(&from_first), "the first move saw the second's instance");
            assert!(nothing_more(&from_second), "the second move saw the first's instance");

            a.release().expect("release");
            b.release().expect("release");
            first.finish();
            second.finish();
        });
        assert_eq!(first.unattributed(), 0);
        assert_eq!(second.unattributed(), 0);
    }

    /// A PACS that omits Move Originator Message ID (it is type 3) still works
    /// while one move is in flight.
    #[test]
    fn an_untagged_sub_operation_goes_to_the_one_move_in_flight() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 262_144).expect("bind");
        let port = listener.port();
        let ticket = listener.register();

        std::thread::scope(|scope| {
            let instances = drained(&ticket, scope);
            let (assoc, stored) = store_as_pacs(port, "1.2.3.9", None);
            stored.expect("stored without an originator id");
            assert_eq!(one(&instances).as_deref(), Ok("1.2.3.9"));
            assoc.release().expect("release");
            ticket.finish();
        });
        assert_eq!(ticket.unattributed(), 0);
    }

    /// With several moves in flight and no tag there is nothing to go by, so the
    /// sub-operation is refused rather than delivered into the wrong requester's
    /// response — and every move in flight reports it as failed, since none can
    /// prove it was not its.
    #[test]
    fn an_untagged_sub_operation_is_refused_with_several_moves_in_flight() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 262_144).expect("bind");
        let port = listener.port();
        let first = listener.register();
        let second = listener.register();

        std::thread::scope(|scope| {
            let from_first = drained(&first, scope);
            let from_second = drained(&second, scope);

            let (assoc, stored) = store_as_pacs(port, "1.2.3.7", None);
            assert!(stored.is_err(), "the sub-operation must be refused, not guessed at");
            assert!(nothing_more(&from_first) && nothing_more(&from_second));

            let _ = assoc.abort();
            first.finish();
            second.finish();
        });
        assert_eq!(first.unattributed(), 1, "the first move reports it as failed");
        assert_eq!(second.unattributed(), 1, "and so does the second");
    }

    /// A PACS delivering over two associations at once gets both served: the
    /// second is not held back until the first is released.
    #[test]
    fn concurrent_sub_operation_associations_are_served_at_once() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 262_144).expect("bind");
        let port = listener.port();
        let ticket = listener.register();

        let mut received = std::thread::scope(|scope| {
            let instances = drained(&ticket, scope);

            let (first, stored) = store_as_pacs(port, "1.2.3.1", Some(ticket.message_id()));
            stored.expect("first");
            let id = ticket.message_id();
            let (second_tx, second_rx) = mpsc::channel();
            scope.spawn(move || {
                let (second, stored) = store_as_pacs(port, "1.2.3.2", Some(id));
                stored.expect("second");
                second_tx.send(()).unwrap();
                second.release().expect("second release");
            });
            second_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("the second association waited for the first to be released");
            first.release().expect("first release");
            ticket.finish();

            let mut received = vec![one(&instances).expect("one"), one(&instances).expect("two")];
            received.sort();
            received
        });
        received.dedup();
        assert_eq!(received, ["1.2.3.1", "1.2.3.2"]);
    }

    /// A sub-operation arriving right after the C-MOVE-RQ is served at once.
    /// The old per-retrieve listener polled a non-blocking accept every 10 ms,
    /// which cost up to 10 ms before the first instance and 10 ms per instance
    /// against a PACS that opens an association per sub-operation.
    #[test]
    fn a_sub_operation_is_served_without_a_poll_interval() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 262_144).expect("bind");
        let port = listener.port();
        let ticket = listener.register();

        std::thread::scope(|scope| {
            let instances = drained(&ticket, scope);
            let started = Instant::now();
            let (assoc, stored) = store_as_pacs(port, "1.2.3.1", Some(ticket.message_id()));
            stored.expect("stored");
            one(&instances).expect("the instance arrived");
            let took = started.elapsed();
            assoc.release().expect("release");
            ticket.finish();
            // Generous: the whole handshake and C-STORE happen inside it on
            // loopback, and the old loop could not beat 10 ms at all.
            assert!(took < Duration::from_millis(5), "served after {took:?}");
        });
    }

    /// The listener accepts what `dimse_client.max_pdu_length` says, not
    /// dicom-ul's 32762: it is the C-STORE PDUs of the move that travel over it.
    #[test]
    fn the_listener_accepts_the_configured_max_pdu() {
        let listener = CMoveListener::bind("MOVE-SCP", 0, 131_072).expect("bind");
        let pairs = [(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())];
        let assoc = establish_association_cstore(&pacs_cfg(listener.port()), &pairs, None)
            .expect("association");
        assert_eq!(assoc.acceptor_max_pdu_length(), 131_072);
        assoc.release().expect("release");
    }
}
