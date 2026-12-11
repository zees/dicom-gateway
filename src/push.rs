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
//! Unified retrieve → deliver pipeline shared by SEND-RS and C-MOVE.
//!
//! `execute_push` drives one or more retrieve calls and delivers every returned
//! instance to the chosen `PushDelivery` target.  Callers supply the scope list:
//! for SEND-RS, this is the result of a prior `backend.find()`; for C-MOVE, it
//! is the single identifier dataset from the C-MOVE-RQ acting as a synthetic
//! one-element scope list.

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::future::{poll_fn, Future};
use std::io::{Read, Write};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, PoisonError};
use std::time::SystemTime;

use anyhow::anyhow;
use bytes::Bytes;
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use dicom_ul::association::CloseSocket;
use dicom_ul::ClientAssociation;
use futures_util::future::maybe_done;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::{
    audit::context::TransferAudit,
    backend::{Backend, BackendTrait, InstanceData, InstanceId, RetrieveOptions, ScopeInventory, SendResult, SendStatus},
    config::DimseClientConfig,
    dicomweb::client::stow::StowClient,
    error::GatewayError,
    dimse::scp::pdu::{extract_transfer_uids, instance_ids, transcode_dataset},
    dimse::scu::{
        client::{establish_association_cstore, establish_association_cstore_tls},
        cstore::execute_cstore,
    },
    dimse::STORAGE_SOP_CLASSES,
    perf::{AssocMeter, AssocOutcome, AssocPurpose, OpMeter},
    tui::{state::{TransferEntry, TransferProtocol}, GatewayState},
};

const STUDY_UID_TAG:  Tag = Tag(0x0020, 0x000D);
const SERIES_UID_TAG: Tag = Tag(0x0020, 0x000E);
const SOP_UID_TAG:    Tag = Tag(0x0008, 0x0018);

// ── Delivery target ───────────────────────────────────────────────────────────

/// How retrieved instances should be forwarded to the remote destination.
#[allow(clippy::large_enum_variant)]
pub enum PushDelivery {
    /// Forward each instance to a DICOMweb STOW-RS endpoint.
    StowRs {
        client: StowClient,
    },
    /// Forward each instance to a DICOM destination via C-STORE.
    DimseCStore {
        cfg: DimseClientConfig,
        gateway: Arc<GatewayState>,
        /// `Some((aet, msg_id))` when acting as a C-MOVE SCP sub-operation;
        /// `None` for SEND-RS origin-server use.
        move_originator: Option<(String, u16)>,
        dest_aet: String,
        dest_addr: String,
        /// Most C-STORE associations to open at once (at least 1).
        associations: usize,
    },
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Retrieve all instances in `matches` and deliver them via `delivery`.
///
/// `matches` is a slice of DICOM scope objects (from `backend.find()` or
/// synthesised from a C-MOVE identifier).  Each element drives one
/// `backend.retrieve()` call; the retrieve expands naturally to all instances
/// within that scope (Study / Series / Instance level).
///
/// `level` controls how `extract_scope` interprets each match object.
///
/// Both delivery modes stream: each instance is forwarded as soon as it
/// arrives from the retrieve stream, so delivery overlaps the backend
/// download. For DIMSE C-STORE delivery, the SOP classes for association
/// negotiation come from backend metadata (`list_sop_classes`), falling back
/// to the standard storage SOP-class list; the outbound connection is opened
/// only after the first instance arrives (an empty retrieve never opens a
/// connection). Up to `associations` C-STORE associations deliver in
/// parallel; extra ones open only while instances queue up.
///
/// `on_progress` is called after every delivered (or failed) instance with the
/// current running counters, on the task awaiting this call. `meter` collects
/// the backend wait, the delivery time and the delivered instances for the
/// Performance tab. `audit`, when set, counts every retrieved instance on
/// its backend leg and its delivery on the destination leg (plan 43).
#[allow(clippy::too_many_arguments)]
pub async fn execute_push(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    delivery: PushDelivery,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
    mut on_progress: impl FnMut(SendResult) + Send,
) -> SendResult {
    let is_instance_level = matches!(level.to_ascii_uppercase().as_str(), "IMAGE" | "INSTANCE");
    let mut result = SendResult {
        status:    SendStatus::Pending,
        // For instance-level scopes we know the count upfront; otherwise unknown.
        remaining: if is_instance_level { matches.len() as u16 } else { 0 },
        ..Default::default()
    };

    match delivery {
        PushDelivery::StowRs { client } => {
            push_stow(backend, matches, level, &client, token, meter, audit.as_ref(), &mut result, &mut on_progress).await;
        }

        PushDelivery::DimseCStore { cfg, gateway, move_originator, dest_aet, dest_addr, associations } => {
            let target = CStoreTarget { cfg, gateway, move_originator, dest_aet, dest_addr };
            push_dimse_streaming(
                backend, matches, level, target, associations.max(1), token, meter, audit.clone(), &mut result,
                &mut on_progress,
            ).await;
        }
    }
    if let Some(audit) = &audit {
        audit.complete();
    }

    // Determine terminal status.  Empty find/retrieve → Failure (per Supplement 248).
    // C-MOVE callers apply their own status rules on top of the returned counters.
    result.status = if result.completed > 0 && result.failed == 0 && result.warning == 0 {
        SendStatus::Success
    } else if result.completed > 0 {
        SendStatus::Warning
    } else {
        SendStatus::Failure
    };

    result
}

// ── STOW-RS delivery ──────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
async fn push_stow(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    client: &StowClient,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<&TransferAudit>,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    for obj in matches {
        let scope = match extract_scope(obj, level) {
            Some(s) => s,
            None => {
                warn!("execute_push: match missing UIDs, skipping");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        let mut rx = match meter.backend(backend.retrieve(&scope, token, &RetrieveOptions::default())).await {
            Ok(rx) => rx,
            Err(e) => {
                warn!(error = %e, "execute_push: retrieve failed");
                result.failed += 1;
                result.remaining = result.remaining.saturating_sub(1);
                on_progress(result.clone());
                continue;
            }
        };

        while let Some(chunk) = meter.backend(rx.recv()).await {
            let data = match chunk {
                Ok(d) => d,
                Err(e) => {
                    warn!(error = %e, "execute_push: retrieve stream error");
                    result.failed = result.failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    on_progress(result.clone());
                    continue;
                }
            };

            let sop = data.sop_instance_uid.clone();
            let ids = audit.map(|_| instance_ids(&data));
            // The SEND-RS destination is a third party named per request, not the
            // configured backend, so it gets the client's own token — never the
            // backend's fallback `auth_token`.
            let delivered = meter.delivery_async(client.store_instance(&data, token)).await;
            if let (Some(audit), Some(ids)) = (audit, &ids) {
                audit.add(ids, &data.sop_class_uid, Some(delivered.is_ok()), Some(true));
            }
            match delivered {
                Ok(()) => {
                    info!(sop = %sop, "execute_push: delivered via STOW-RS");
                    result.completed += 1;
                    meter.instance(&data.sop_class_uid, &sop);
                    meter.bytes(data.payload.len());
                    meter.first();
                }
                Err(e) => {
                    warn!(sop = %sop, error = %e, "execute_push: STOW delivery failed");
                    result.failed += 1;
                    result.failed_uids.push(sop);
                }
            }
            result.remaining = result.remaining.saturating_sub(1);
            on_progress(result.clone());
        }
    }
}

// ── DIMSE C-STORE delivery ────────────────────────────────────────────────────

/// Flattens the per-scope retrieve receivers into one instance stream.
/// Scope errors (missing UIDs, failed retrieve) and stream errors are counted
/// into `failed`; `next` only ever yields successfully retrieved instances.
struct InstanceStream<'a> {
    backend: &'a Backend,
    matches: std::slice::Iter<'a, InMemDicomObject>,
    level: &'a str,
    token: Option<&'a str>,
    meter: &'a OpMeter,
    rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>,
}

impl<'a> InstanceStream<'a> {
    fn new(
        backend: &'a Backend,
        matches: &'a [InMemDicomObject],
        level: &'a str,
        token: Option<&'a str>,
        meter: &'a OpMeter,
    ) -> Self {
        Self { backend, matches: matches.iter(), level, token, meter, rx: None }
    }

    async fn next(&mut self, failed: &mut u16) -> Option<InstanceData> {
        loop {
            let meter = self.meter;
            if let Some(rx) = &mut self.rx {
                match meter.backend(rx.recv()).await {
                    Some(Ok(data)) => return Some(data),
                    Some(Err(e)) => {
                        warn!(error = %e, "execute_push: retrieve stream error");
                        *failed = failed.saturating_add(crate::error::GatewayError::failed_instances(&e));
                    }
                    None => self.rx = None,
                }
                continue;
            }
            let obj = self.matches.next()?;
            match extract_scope(obj, self.level) {
                None => {
                    warn!("execute_push: match missing UIDs, skipping");
                    *failed += 1;
                }
                Some(scope) => match meter.backend(self.backend.retrieve(&scope, self.token, &RetrieveOptions::default())).await {
                    Ok(rx) => self.rx = Some(rx),
                    Err(e) => {
                        warn!(error = %e, "execute_push: retrieve failed");
                        *failed += 1;
                    }
                },
            }
        }
    }
}

/// The distinct SOP classes and the instance count of every scope in
/// `matches`, from backend metadata (`list_sop_classes`, one QIDO-RS query per
/// scope for the DICOMweb backend). `None` when the backend has no cheap
/// listing for one of them, or it failed.
async fn list_scopes(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    token: Option<&str>,
) -> Option<ScopeInventory> {
    let mut listed = ScopeInventory::default();
    for obj in matches {
        let Some(scope) = extract_scope(obj, level) else { continue };
        match backend.list_sop_classes(&scope, token).await {
            Ok(Some(mut inventory)) => {
                listed.sop_classes.append(&mut inventory.sop_classes);
                listed.instances += inventory.instances;
            }
            Ok(None) => return None,
            Err(e) => {
                warn!(error = %e, "execute_push: SOP-class listing failed; proposing standard storage classes");
                return None;
            }
        }
    }
    Some(listed)
}

/// SOP-class / transfer-syntax pairs to propose for the outbound association,
/// and the number of instances in scope when the backend could count them.
///
/// Preferred: the distinct SOP classes `listed` from backend metadata, each
/// proposed with the first instance's transfer syntax (every proposed context
/// also offers Explicit and Implicit VR LE as alternatives). Fallback when the
/// backend has no cheap listing: the base list — the standard storage
/// SOP-class list, the operator's `extra_sop_classes`, and the classes the
/// DIMSE backend learned. The first instance's own class comes first, so the
/// association's context limit never leaves it out. An instance whose class
/// still has no accepted context is delivered over a supplementary
/// association (see `push_dimse_one`).
fn negotiate_sop_pairs(
    backend: &Backend,
    listed: Option<ScopeInventory>,
    first: &InstanceData,
    extra_sop_classes: &[String],
) -> (Vec<(String, String)>, Option<usize>) {
    let listed = listed.filter(|l| !l.sop_classes.is_empty());
    let mut ordered = vec![first.sop_class_uid.clone()];
    let total = match listed {
        Some(listed) => {
            ordered.extend(listed.sop_classes);
            Some(listed.instances)
        }
        None => {
            ordered.extend(STORAGE_SOP_CLASSES.iter().map(|c| c.to_string()));
            ordered.extend(extra_sop_classes.iter().map(|c| c.trim().to_string()));
            ordered.extend(backend.learned_sop_classes());
            None
        }
    };
    let mut seen = std::collections::HashSet::new();
    let pairs: Vec<(String, String)> = ordered
        .into_iter()
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .map(|c| (c, first.transfer_syntax.clone()))
        .collect();
    info!(contexts = pairs.len(), source = if total.is_some() { "listed" } else { "base" },
          "execute_push: C-STORE storage negotiation");
    (pairs, total)
}

/// Where the C-STORE sub-operations go.
struct CStoreTarget {
    cfg: DimseClientConfig,
    gateway: Arc<GatewayState>,
    move_originator: Option<(String, u16)>,
    dest_aet: String,
    dest_addr: String,
}

impl CStoreTarget {
    /// Times one association to the destination for the Performance tab,
    /// from its first connect attempt until it is dropped.
    fn assoc_meter(&self) -> AssocMeter {
        let gateway = &self.gateway;
        AssocMeter::outbound(
            Arc::clone(&gateway.perf),
            gateway.next_seq(),
            self.dest_addr.clone(),
            &self.dest_aet,
            AssocPurpose::Destination,
        )
    }
}

/// How a failed association request is filed: a peer that kept rejecting it
/// as transient is busy, anything else a failed negotiation.
fn establish_outcome(e: &GatewayError) -> AssocOutcome {
    match e {
        GatewayError::BackendBusy(_) => AssocOutcome::PeerBusy,
        _ => AssocOutcome::NegotiationFailed,
    }
}

/// How one instance's C-STORE ended.
enum SubOp {
    Completed,
    Failed { sop: String },
}

/// What the delivery workers and the stream feeder tell the driver.
enum Event {
    SubOp(SubOp),
    /// The retrieve lost this many instances before they reached a worker.
    RetrieveFailed(u16),
    /// The stream is exhausted: this many instances will each report a `SubOp`.
    StreamEnd { dispatched: usize },
    /// A worker exited.
    Exited,
}

/// The workers of one delivery, for deciding when to start another and for
/// noticing that none is left.
#[derive(Default)]
struct PoolState {
    /// Started and not yet exited.
    live: usize,
    /// Still establishing their association.
    connecting: usize,
    /// Holding an established association.
    connected: usize,
    /// Every worker has exited and the queue is closed.
    closed: bool,
}

/// State the driver shares with the worker threads.
struct Shared {
    target: CStoreTarget,
    token: Option<String>,
    meter: OpMeter,
    sop_pairs: Vec<(String, String)>,
    /// The work queue. Only workers lock it, so an idle worker blocking on it
    /// never holds up the driver.
    queue: std::sync::Mutex<mpsc::Receiver<InstanceData>>,
    /// Instances whose association broke under them, for another association
    /// to deliver. Each gets one more attempt only.
    retry: std::sync::Mutex<VecDeque<InstanceData>>,
    events: mpsc::UnboundedSender<Event>,
    pool: std::sync::Mutex<PoolState>,
    /// An extra association was refused, or dropped before it stored anything,
    /// during this delivery: open no more.
    extras_off: AtomicBool,
    audit: Option<TransferAudit>,
}

impl Shared {
    fn pool(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.pool.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn retry(&self) -> std::sync::MutexGuard<'_, VecDeque<InstanceData>> {
        self.retry.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The next instance for a worker, and whether it is a retry. Retries go
    /// first, but only to a `proven` worker — the first association, or one
    /// that has stored something: a destination that drops extra associations
    /// would drop a fresh one's retry too. A worker blocked on an idle queue
    /// picks a retry up with the next queued instance or, at the latest, when
    /// the queue ends.
    fn next_instance(&self, proven: bool) -> Option<(InstanceData, bool)> {
        let retry = || if proven { self.retry().pop_front() } else { None };
        if let Some(data) = retry() {
            return Some((data, true));
        }
        match self.queue.lock().unwrap_or_else(PoisonError::into_inner).blocking_recv() {
            Some(data) => Some((data, false)),
            None => retry().map(|data| (data, true)),
        }
    }

    fn dest_label(&self) -> String {
        format!("{}@{}", self.target.dest_aet, self.target.dest_addr)
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Whether the feeder should open another association now: instances are
    /// queuing up, no association is still being set up, fewer than `max`
    /// are open, and none was refused during this delivery.
    fn wants_extra(&self, queue_full: bool, max: usize) -> bool {
        if !queue_full || self.extras_off.load(Ordering::Relaxed) {
            return false;
        }
        let pool = self.pool();
        !pool.closed && pool.connecting == 0 && pool.live < max
    }
}

/// Start a worker unless every earlier one has already exited.
fn spawn_worker(shared: &Arc<Shared>, primary: bool) {
    {
        let mut pool = shared.pool();
        if pool.closed {
            return;
        }
        pool.live += 1;
        pool.connecting += 1;
    }
    let shared = Arc::clone(shared);
    tokio::task::spawn_blocking(move || run_worker(&shared, primary));
}

/// Stream instances from the backend to a DIMSE destination over up to
/// `associations` parallel C-STORE associations.
///
/// The first instance is awaited *before* connecting, so an empty retrieve
/// never opens a connection. Association negotiation uses backend metadata
/// instead of the (not yet retrieved) instances, listed while the first
/// instance downloads; each subsequent instance is delivered as it arrives,
/// overlapping the backend download.
///
/// Instances go through a bounded queue to worker threads, each owning one
/// association. The first worker starts with the first instance; another
/// starts only when the queue is full, so a small move still opens exactly one
/// association. Each worker connects before it takes an instance, so a slow or
/// refused extra association never holds one. The driver applies the workers'
/// outcomes to `result` and reports progress; it returns once every instance
/// has an outcome and every established association is released.
#[allow(clippy::too_many_arguments)]
async fn push_dimse_streaming(
    backend: &Backend,
    matches: &[InMemDicomObject],
    level: &str,
    target: CStoreTarget,
    associations: usize,
    token: Option<&str>,
    meter: &OpMeter,
    audit: Option<TransferAudit>,
    result: &mut SendResult,
    on_progress: &mut impl FnMut(SendResult),
) {
    let mut stream = InstanceStream::new(backend, matches, level, token, meter);

    // The listing does not need the first instance, so it runs while that
    // downloads rather than after it. Only the first instance is waited for
    // here — as the metered backend wait; the listing's remainder, if any,
    // is waited for below. An empty retrieve drops the listing unfinished.
    // Scoped to the meter, so the backend times the listing for this
    // operation, although it runs beside the metered wait.
    let mut listing = pin!(maybe_done(meter.scoped(list_scopes(backend, matches, level, token))));
    let first = {
        let mut first = pin!(stream.next(&mut result.failed));
        poll_fn(|cx| {
            let _ = listing.as_mut().poll(cx);
            first.as_mut().poll(cx)
        })
        .await
    };
    let Some(first) = first else {
        on_progress(result.clone());
        return;
    };
    meter.backend(listing.as_mut()).await;
    let listed = listing.as_mut().take_output().flatten();

    let (sop_pairs, total) = negotiate_sop_pairs(backend, listed, &first, &target.cfg.extra_sop_classes);
    if let Some(total) = total {
        result.remaining = u16::try_from(total).unwrap_or(u16::MAX);
    }

    let (queue_tx, queue_rx) = mpsc::channel::<InstanceData>(associations);
    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<Event>();
    let shared = Arc::new(Shared {
        target,
        token: token.map(String::from),
        meter: meter.clone(),
        sop_pairs,
        queue: std::sync::Mutex::new(queue_rx),
        retry: Default::default(),
        events: events_tx,
        pool: Default::default(),
        extras_off: AtomicBool::new(false),
        audit,
    });

    // Feeds the queue. A separate future rather than a `select!` arm: a
    // retrieve call cancelled half-way would lose its scope.
    let feeder = async {
        spawn_worker(&shared, true);
        let mut dispatched = 0usize;
        let mut next = Some(first);
        while let Some(data) = next.take() {
            dispatched += 1;
            if shared.wants_extra(queue_tx.capacity() == 0, associations) {
                spawn_worker(&shared, false);
            }
            // Fails only once every worker has exited: nothing is left to
            // deliver over, as when the one association failed.
            if let Err(mpsc::error::SendError(data)) = queue_tx.send(data).await {
                shared.send(Event::SubOp(SubOp::Failed { sop: data.sop_instance_uid }));
            }
            let mut lost = 0u16;
            next = stream.next(&mut lost).await;
            if lost > 0 {
                shared.send(Event::RetrieveFailed(lost));
            }
        }
        // Idle workers see the queue end and release their associations.
        drop(queue_tx);
        shared.send(Event::StreamEnd { dispatched });
    };

    let driver = async {
        let mut expected = None;
        let mut finished = 0usize;
        // Workers still setting up an association are not waited for: they
        // find the queue closed and release on their own.
        while expected != Some(finished) || shared.pool().connected > 0 {
            let Some(event) = events_rx.recv().await else { break };
            match event {
                Event::SubOp(SubOp::Completed) => {
                    finished += 1;
                    result.completed += 1;
                    result.remaining = result.remaining.saturating_sub(1);
                }
                Event::SubOp(SubOp::Failed { sop }) => {
                    finished += 1;
                    result.failed += 1;
                    result.failed_uids.push(sop);
                    result.remaining = result.remaining.saturating_sub(1);
                }
                Event::RetrieveFailed(n) => {
                    result.failed = result.failed.saturating_add(n);
                    result.remaining = result.remaining.saturating_sub(n);
                }
                Event::StreamEnd { dispatched } => {
                    expected = Some(dispatched);
                    continue;
                }
                Event::Exited => continue,
            }
            on_progress(result.clone());
        }
    };

    tokio::join!(feeder, driver);
}

/// One delivery worker, on a blocking thread: establish an association, then
/// C-STORE instances from the queue until it ends.
fn run_worker(shared: &Shared, primary: bool) {
    let exit = WorkerExit { shared, connected: Cell::new(false), in_flight: Cell::new(None) };
    let (cfg, meter) = (&shared.target.cfg, &shared.meter);
    let token = shared.token.as_deref();
    let mut assoc_meter = shared.target.assoc_meter();
    // TLS and plain associations carry different socket types, hence the two
    // arms; both feed the same generic delivery loop.
    let refused = if cfg.use_tls_enabled() {
        match meter.delivery(|| establish_association_cstore_tls(cfg, &shared.sop_pairs, token)) {
            Ok(assoc) => return deliver_queue(assoc, &exit, assoc_meter, primary),
            Err(e) => e,
        }
    } else {
        match meter.delivery(|| establish_association_cstore(cfg, &shared.sop_pairs, token)) {
            Ok(assoc) => return deliver_queue(assoc, &exit, assoc_meter, primary),
            Err(e) => e,
        }
    };
    assoc_meter.set_outcome(establish_outcome(&refused));

    let dest = shared.dest_label();
    if primary {
        warn!(destination = %dest, error = %refused, "execute_push: C-STORE association failed");
    } else {
        shared.extras_off.store(true, Ordering::Relaxed);
        note_refused_extra(&dest, &refused);
    }
}

/// Log a refused extra association at `info` the first time per destination
/// in this process, at `debug` after that. Later moves still try: a
/// destination that was only busy is not locked out for good.
fn note_refused_extra(dest: &str, error: &dyn std::fmt::Display) {
    static SEEN: OnceLock<std::sync::Mutex<HashSet<String>>> = OnceLock::new();
    let first = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(dest.to_string());
    if first {
        info!(destination = %dest, error = %error,
              "destination does not accept additional associations; continuing with fewer");
    } else {
        debug!(destination = %dest, error = %error, "additional C-STORE association refused");
    }
}

/// C-STORE instances from the queue over `assoc` until the queue ends or the
/// association breaks, then release it.
///
/// An instance lost to a broken association goes back for another
/// association, once. Some destinations accept more associations than they
/// serve and drop the extra ones on their first C-STORE; an extra association
/// that breaks before it stored anything counts as refused, so no more open.
fn deliver_queue<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    exit: &WorkerExit<'_>,
    mut assoc_meter: AssocMeter,
    primary: bool,
) {
    let shared = exit.shared;
    assoc_meter.established(&shared.target.dest_aet);
    {
        let mut pool = shared.pool();
        pool.connecting -= 1;
        pool.connected += 1;
    }
    exit.connected.set(true);

    let mut msg_id: u16 = 1;
    let mut answered = 0usize;
    while let Some((data, retried)) = shared.next_instance(primary || answered > 0) {
        let sop = data.sop_instance_uid.clone();
        exit.in_flight.set(Some(sop.clone()));
        let spare = (!retried).then(|| data.clone());
        let (outcome, usable) = push_dimse_one(&mut assoc, &mut assoc_meter, data, msg_id, shared, retried);
        msg_id = msg_id.wrapping_add(1);
        if usable {
            exit.in_flight.set(None);
            shared.send(Event::SubOp(outcome));
            answered += 1;
            continue;
        }
        // The association broke. The other workers carry on with the rest.
        if !primary && answered == 0 {
            shared.extras_off.store(true, Ordering::Relaxed);
            note_refused_extra(&shared.dest_label(), &"association dropped before its first C-STORE completed");
        }
        match spare {
            Some(data) => {
                info!(sop = %sop, "execute_push: association lost; retrying the instance on another association");
                shared.retry().push_back(data);
            }
            None => shared.send(Event::SubOp(outcome)),
        }
        exit.in_flight.set(None);
        let _ = assoc.abort();
        return;
    }
    if shared.meter.delivery(|| assoc.release()).is_ok() {
        assoc_meter.set_outcome(AssocOutcome::Released);
    }
}

/// Accounts for a worker leaving, however it leaves. The last one out closes
/// the queue and fails what is still in it and in the retries — nothing else
/// would deliver it.
struct WorkerExit<'a> {
    shared: &'a Shared,
    connected: Cell<bool>,
    /// The instance taken from the queue and not yet reported.
    in_flight: Cell<Option<String>>,
}

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        let shared = self.shared;
        if let Some(sop) = self.in_flight.take() {
            shared.send(Event::SubOp(SubOp::Failed { sop }));
        }
        let last = {
            let mut pool = shared.pool();
            if self.connected.get() {
                pool.connected -= 1;
            } else {
                pool.connecting -= 1;
            }
            pool.live -= 1;
            pool.closed |= pool.live == 0;
            pool.live == 0
        };
        if last {
            let mut queue = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.close();
            let retries = std::mem::take(&mut *shared.retry());
            for data in std::iter::from_fn(|| queue.try_recv().ok()).chain(retries) {
                shared.send(Event::SubOp(SubOp::Failed { sop: data.sop_instance_uid }));
            }
        }
        shared.send(Event::Exited);
    }
}

/// Deliver one instance via C-STORE on an established association. Returns
/// the outcome and whether the association is still usable — it is not after
/// a transport failure, as opposed to a failure status from the destination.
/// An instance whose first attempt broke the association is retried
/// elsewhere, so only a usable outcome or a `retried` one is final and audited.
fn push_dimse_one<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    data: InstanceData,
    msg_id: u16,
    shared: &Shared,
    retried: bool,
) -> (SubOp, bool) {
    let audited = shared.audit.as_ref().map(|audit| (audit, instance_ids(&data), data.sop_class_uid.clone()));
    let (outcome, usable) = push_dimse_attempt(assoc, assoc_meter, data, msg_id, shared);
    if let Some((audit, ids, sop_class)) = audited
        && (usable || retried)
    {
        audit.add(&ids, &sop_class, Some(matches!(outcome, SubOp::Completed)), Some(true));
    }
    (outcome, usable)
}

fn push_dimse_attempt<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    data: InstanceData,
    msg_id: u16,
    shared: &Shared,
) -> (SubOp, bool) {
    let target = &shared.target;
    let CStoreTarget { gateway, move_originator, dest_aet, dest_addr, .. } = target;
    let move_originator = move_originator.as_ref().map(|(a, m)| (a.as_str(), *m));
    let (token, meter) = (shared.token.as_deref(), &shared.meter);

    let sop_class = data.sop_class_uid;
    let sop_inst  = data.sop_instance_uid.clone();
    let data_ts   = data.transfer_syntax;
    let raw_bytes = match data.payload.bytes() {
        Ok(bytes) => bytes,
        Err(e) => {
            warn!(error = %e, sop = %sop_inst, "execute_push: cannot read instance");
            return (SubOp::Failed { sop: sop_inst }, true);
        }
    };

    // Extract study / series UIDs for TUI display (best-effort, early-stop read).
    let (study_uid, series_uid) = extract_transfer_uids(&raw_bytes, &data_ts);

    // Look up the accepted presentation context for this SOP class.
    let pc_info = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()));

    let mut usable = true;
    let outcome = match pc_info {
        Some((pc_id, negotiated_ts)) => transcode_dataset(raw_bytes, &data_ts, &negotiated_ts)
            .and_then(|bytes| {
                let sent = send_cstore(assoc, pc_id, &sop_class, &sop_inst, bytes, msg_id, move_originator, meter);
                usable = note_stored(&sent, assoc_meter);
                sent
            }),
        // The up-front proposal did not cover this class — the backend could
        // not list its classes, or the destination refused that context.
        // Propose exactly this instance's class on an association of its own
        // rather than dropping the instance.
        None => {
            info!(sop_class = %sop_class, sop = %sop_inst,
                  "execute_push: no accepted PC; delivering over a supplementary association");
            store_supplementary(target, token, &sop_class, &sop_inst, raw_bytes, &data_ts, move_originator, meter)
        }
    };

    match outcome {
        Ok(size) => {
            info!(sop = %sop_inst, "execute_push: delivered via C-STORE");
            meter.instance(&sop_class, &sop_inst);
            meter.bytes(size);
            meter.first();
            gateway.push_outgoing(TransferEntry {
                seq: 0, // numbered on push
                sop_instance_uid: sop_inst,
                sop_class_uid: sop_class,
                study_instance_uid: study_uid,
                series_instance_uid: series_uid,
                peer_aet: dest_aet.clone(),
                peer_addr: dest_addr.clone(),
                incoming: false,
                protocol: TransferProtocol::Dimse,
                time: SystemTime::now(),
            });
            (SubOp::Completed, true)
        }
        Err(e) => {
            warn!(sop = %sop_inst, error = %e, "execute_push: C-STORE failed");
            (SubOp::Failed { sop: sop_inst }, usable)
        }
    }
}

/// C-STORE one instance on `pc_id`; returns the bytes sent.
#[allow(clippy::too_many_arguments)]
fn send_cstore<S: Read + Write + CloseSocket>(
    assoc: &mut ClientAssociation<S>,
    pc_id: u8,
    sop_class: &str,
    sop_inst: &str,
    bytes: Bytes,
    msg_id: u16,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let size = bytes.len() as u64;
    meter.delivery(|| execute_cstore(assoc, pc_id, sop_class, sop_inst, bytes, msg_id, move_originator))?;
    Ok(size)
}

/// Count a C-STORE the destination answered on `assoc_meter`. Returns whether
/// it was answered — whether the association is still usable: a failure
/// status is an answer, a transport failure is not.
fn note_stored(sent: &anyhow::Result<u64>, assoc_meter: &mut AssocMeter) -> bool {
    let answered = sent
        .as_ref()
        .err()
        .is_none_or(|e| matches!(e.downcast_ref(), Some(GatewayError::DimseStatus(_))));
    if answered {
        assoc_meter.stored(sent.as_ref().ok().copied());
    }
    answered
}

/// Deliver one instance over an association proposing only its own class.
#[allow(clippy::too_many_arguments)]
fn store_supplementary(
    target: &CStoreTarget,
    token: Option<&str>,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let cfg = &target.cfg;
    let pairs = [(sop_class.to_string(), data_ts.to_string())];
    let mut assoc_meter = target.assoc_meter();
    if cfg.use_tls_enabled() {
        let assoc = meter.delivery(|| establish_association_cstore_tls(cfg, &pairs, token));
        let assoc = note_established(assoc, &mut assoc_meter, &target.dest_aet)?;
        store_and_release(assoc, &mut assoc_meter, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    } else {
        let assoc = meter.delivery(|| establish_association_cstore(cfg, &pairs, token));
        let assoc = note_established(assoc, &mut assoc_meter, &target.dest_aet)?;
        store_and_release(assoc, &mut assoc_meter, sop_class, sop_inst, raw_bytes, data_ts, move_originator, meter)
    }
}

/// Pass an association request's result through, noting it on `assoc_meter`.
fn note_established<T>(
    result: Result<T, GatewayError>,
    assoc_meter: &mut AssocMeter,
    dest_aet: &str,
) -> Result<T, GatewayError> {
    match &result {
        Ok(_) => assoc_meter.established(dest_aet),
        Err(e) => assoc_meter.set_outcome(establish_outcome(e)),
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn store_and_release<S: Read + Write + CloseSocket>(
    mut assoc: ClientAssociation<S>,
    assoc_meter: &mut AssocMeter,
    sop_class: &str,
    sop_inst: &str,
    raw_bytes: Bytes,
    data_ts: &str,
    move_originator: Option<(&str, u16)>,
    meter: &OpMeter,
) -> anyhow::Result<u64> {
    let outcome = assoc.presentation_contexts().iter()
        .find(|pc| pc.abstract_syntax == sop_class)
        .map(|pc| (pc.id, pc.transfer_syntax.clone()))
        .ok_or_else(|| anyhow!("destination does not accept SOP class {sop_class}"))
        .and_then(|(pc_id, ts)| {
            let bytes = transcode_dataset(raw_bytes, data_ts, &ts)?;
            let sent = send_cstore(&mut assoc, pc_id, sop_class, sop_inst, bytes, 1, move_originator, meter);
            note_stored(&sent, assoc_meter);
            sent
        });
    if meter.delivery(|| assoc.release()).is_ok() {
        assoc_meter.set_outcome(AssocOutcome::Released);
    }
    outcome
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn extract_scope(obj: &InMemDicomObject, level: &str) -> Option<InstanceId> {
    let study_uid = extract_uid(obj, STUDY_UID_TAG)?;
    match level.to_ascii_uppercase().as_str() {
        "IMAGE" | "INSTANCE" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            let sop_uid    = extract_uid(obj, SOP_UID_TAG)?;
            Some(InstanceId::Instance { study_uid, series_uid, sop_uid })
        }
        "SERIES" => {
            let series_uid = extract_uid(obj, SERIES_UID_TAG)?;
            Some(InstanceId::Series { study_uid, series_uid })
        }
        _ => Some(InstanceId::Study { study_uid }),
    }
}

fn extract_uid(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}


#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_ul::association::server::{ServerAssociation, ServerAssociationOptions};
    use dicom_ul::pdu::writer::write_pdu;
    use dicom_ul::pdu::{
        AssociationRJ, AssociationRJResult, AssociationRJServiceUserReason, AssociationRJSource,
        PDataValue, PDataValueType, Pdu,
    };

    use crate::backend::{Payload, ScopeInventory};
    use crate::config::{DimseClientConfig, RetrieveMethod};
    use crate::dimse::scp::pdu::encode_dataset;
    use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};
    use crate::dimse::{EXPLICIT_VR_LE, IMPLICIT_VR_LE, STORAGE_SOP_CLASSES};
    use crate::tui::state::{GatewayConfig, GatewayState};

    use super::*;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn test_gateway() -> Arc<GatewayState> {
        GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        })
    }

    fn dest_cfg(port: u16) -> DimseClientConfig {
        DimseClientConfig {
            host: "127.0.0.1".to_string(),
            port,
            calling_ae_title: "GATEWAY".to_string(),
            called_ae_title: "DEST-SCP".to_string(),
            max_connections: 1,
            acquire_timeout_secs: 300,
            max_pdu_length: 262_144,
            parallel_retrieve_threshold: 0,
            retrieve_associations: 4,
            idle_association_secs: 0,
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
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    fn ct_instance(sop_uid: &str) -> InstanceData {
        InstanceData {
            sop_class_uid: CT_STORAGE.to_string(),
            sop_instance_uid: sop_uid.to_string(),
            transfer_syntax: IMPLICIT_VR_LE.to_string(),
            payload: Default::default(),
        }
    }

    fn study_identifier(study_uid: &str) -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(
            STUDY_UID_TAG,
            VR::UI,
            PrimitiveValue::Str(study_uid.to_string()),
        ));
        obj
    }

    const PRIVATE_STORAGE: &str = "1.2.826.0.1.3680043.2.1234.5.1";

    fn stream_backend(rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>) -> Backend {
        Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(rx)),
            retrieve_options: Default::default(),
            inventory: None,
        }
    }

    /// Minimal C-STORE SCP destination: accepts `associations` associations,
    /// each served on its own thread (a supplementary association opens while
    /// the main one is still up), responds to every C-STORE-RQ with success,
    /// counts received instances.
    fn start_cstore_dest(associations: usize) -> (u16, Arc<Mutex<usize>>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(Mutex::new(0usize));
        let count_clone = Arc::clone(&count);

        let handle = std::thread::spawn(move || {
            let sessions: Vec<_> = (0..associations)
                .map(|_| {
                    let (stream, _) = listener.accept().unwrap();
                    let count = Arc::clone(&count_clone);
                    std::thread::spawn(move || serve_cstore_association(stream, &count))
                })
                .collect();
            for session in sessions {
                session.join().unwrap();
            }
        });

        (port, count, handle)
    }

    fn serve_cstore_association(stream: std::net::TcpStream, count: &Mutex<usize>) {
        let mut assoc = establish_dest(stream);
        answer_cstores(&mut assoc, count, Duration::ZERO);
    }

    fn establish_dest(stream: std::net::TcpStream) -> ServerAssociation<std::net::TcpStream> {
        let mut opts = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .promiscuous(true);
        for &sc in STORAGE_SOP_CLASSES {
            opts = opts.with_abstract_syntax(sc);
        }
        opts.establish(stream).unwrap()
    }

    /// Answer every C-STORE-RQ with success, `delay` after it arrived, until
    /// the association is released or lost.
    fn answer_cstores(assoc: &mut ServerAssociation<std::net::TcpStream>, count: &Mutex<usize>, delay: Duration) {
        answer_cstores_up_to(assoc, count, delay, usize::MAX);
    }

    /// Like `answer_cstores`, but return without answering once `limit`
    /// C-STOREs were answered and another arrives — the caller then drops the
    /// connection.
    fn answer_cstores_up_to(
        assoc: &mut ServerAssociation<std::net::TcpStream>,
        count: &Mutex<usize>,
        delay: Duration,
        limit: usize,
    ) {
        let mut pending_cmd: Vec<u8> = Vec::new();
        let mut answered = 0usize;
        loop {
            match assoc.receive() {
                Ok(Pdu::PData { data }) => {
                    for pdv in &data {
                        if pdv.value_type == PDataValueType::Command {
                            pending_cmd.extend_from_slice(&pdv.data);
                            if pdv.is_last {
                                let pc_id = pdv.presentation_context_id;
                                if let Ok((sop_class, sop_instance, msg_id, _)) =
                                    parse_c_store_rq_command(&pending_cmd)
                                {
                                    if answered == limit {
                                        return;
                                    }
                                    answered += 1;
                                    std::thread::sleep(delay);
                                    *count.lock().unwrap() += 1;
                                    let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                    let _ = assoc.send(&Pdu::PData {
                                        data: vec![PDataValue {
                                            presentation_context_id: pc_id,
                                            value_type: PDataValueType::Command,
                                            is_last: true,
                                            data: rsp,
                                        }],
                                    });
                                }
                                pending_cmd.clear();
                            }
                        }
                    }
                }
                Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
                _ => break,
            }
        }
    }

    /// Without a class listing from the backend the association proposes the
    /// standard list plus the first instance's class. A later instance of a
    /// class outside that set is delivered over an association of its own
    /// rather than counted as failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_instance_outside_the_negotiated_set_goes_over_a_supplementary_association() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest(2);

        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(2);
        tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
        tx.send(Ok(InstanceData { sop_class_uid: PRIVATE_STORAGE.to_string(), ..ct_instance("1.2.3.4.101") }))
            .await.unwrap();
        drop(tx);

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
            associations: 1,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&stream_backend(Some(rx)), &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
        )
        .await
        .expect("delivery hung");

        assert_eq!((result.completed, result.failed), (2, 0));
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn the_fallback_proposal_includes_the_configured_extra_classes() {
        let (pairs, _) = negotiate_sop_pairs(
            &stream_backend(None), None, &ct_instance("1.2.3.4.100"), &[format!(" {PRIVATE_STORAGE} ")],
        );
        assert!(pairs.contains(&(PRIVATE_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())), "{pairs:?}");
        assert!(pairs.contains(&(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())));
    }

    /// Pins the streaming behaviour: the destination must receive the first
    /// instance while the retrieve stream is still open. The feeder releases
    /// the second instance only after the destination has counted the first —
    /// a drain-first implementation deadlocks here and trips the timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn dimse_delivery_streams_instances_as_they_arrive() {
        let (dest_port, dest_count, dest_handle) = start_cstore_dest(1);

        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(Some(rx))),
            retrieve_options: Default::default(),
            inventory: None,
        };

        let count_for_feeder = Arc::clone(&dest_count);
        tokio::spawn(async move {
            tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while *count_for_feeder.lock().unwrap() < 1 {
                assert!(Instant::now() < deadline, "destination never received the first instance");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tx.send(Ok(ct_instance("1.2.3.4.101"))).await.unwrap();
            // tx drops here — stream ends only after the gated second send.
        });

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
            associations: 1,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
        )
        .await
        .expect("delivery deadlocked — instances were drained before connecting");

        assert_eq!(result.completed, 2);
        assert_eq!(result.failed, 0);
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 2);
    }

    /// The SOP-class listing a C-MOVE runs beside its first download is timed
    /// for the operation, although it is polled outside the metered wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sop_class_listing_is_timed_for_the_move() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        use crate::config::DicomWebConfig;
        use crate::dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};
        use crate::perf::{OpDone, OpKind, Outcome, PerfRecorder};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/instances"))
            // Still running when the first instance has arrived.
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(150)).set_body_json(
                serde_json::json!([{"00080016": {"vr": "UI", "Value": [CT_STORAGE]},
                                    "00080018": {"vr": "UI", "Value": ["1.2.3.4.1"]}}]),
            ))
            .mount(&server)
            .await;
        let part = {
            let meta = dicom_object::FileMetaTableBuilder::new()
                .media_storage_sop_class_uid(CT_STORAGE)
                .media_storage_sop_instance_uid("1.2.3.4.1")
                .transfer_syntax(EXPLICIT_VR_LE)
                .build()
                .unwrap();
            let mut bytes = Vec::new();
            dicom_object::FileDicomObject::new_empty_with_meta(meta).write_all(&mut bytes).unwrap();
            bytes
        };
        let mut body = b"--b\r\nContent-Type: application/dicom\r\n\r\n".to_vec();
        body.extend_from_slice(&part);
        body.extend_from_slice(b"\r\n--b--\r\n");
        Mock::given(method("GET"))
            .and(path("/studies/1.2.3"))
            .respond_with(ResponseTemplate::new(200)
                .set_body_raw(body, "multipart/related; type=\"application/dicom\"; boundary=b"))
            .mount(&server)
            .await;

        let cfg = DicomWebConfig {
            base_url: server.uri(),
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 4,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        let http = crate::dicomweb::client::build_http_client(&cfg).unwrap();
        let backend = Backend::DicomWeb {
            config: Arc::new(cfg.clone()),
            qido: Arc::new(QidoClient::with_client(&cfg, http.clone())),
            wado: Arc::new(WadoClient::with_client(&cfg, http.clone())),
            stow: Arc::new(StowClient::with_client(&cfg, http.clone())),
            http,
            retrieve_pool: crate::limits::FairPool::new(4, cfg.acquire_timeout()),
            listings: Default::default(),
            cache: None,
            token: Arc::new(crate::backend::FallbackToken::new("dicomweb", None)),
        };

        let (dest_port, _, dest_handle) = start_cstore_dest(1);
        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
            associations: 1,
        };
        let meter = OpMeter::start();
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &meter, None, |_| {}),
        )
        .await
        .expect("delivery hung");
        assert_eq!(result.completed, 1);
        dest_handle.join().unwrap();

        let perf = PerfRecorder::new();
        perf.record_op(&meter, OpDone {
            kind: OpKind::CMove, outcome: Outcome::Success, status: None, via: "dicomweb", peer: "SCU".into(), assoc_id: None,
        });
        let op = perf.report(0, 0, 0).ops.remove(0);
        let rows = perf.op_requests(op.seq, 0).unwrap().rows;
        let kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
        assert!(kinds.contains(&"qido"), "the listing is timed: {kinds:?}");
        assert!(kinds.contains(&"wado"), "{kinds:?}");
        assert!(op.dicomweb.unwrap().server_us >= 140_000, "the listing's wait is server time");
    }

    /// An empty retrieve must not open a connection (nothing listens on the
    /// port, so any connection attempt would fail the association and show up
    /// as a Failure status with failed > 0).
    #[tokio::test(flavor = "multi_thread")]
    async fn dimse_delivery_empty_retrieve_never_connects() {
        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![])),
            store_calls: Arc::new(Mutex::new(vec![])),
            retrieve_stream: Arc::new(Mutex::new(None)),
            retrieve_options: Default::default(),
            inventory: None,
        };
        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(1), // port 1 — a connection attempt would fail loudly
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: "127.0.0.1:1".to_string(),
            associations: 1,
        };
        let result = execute_push(
            &backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {},
        ).await;
        assert_eq!(result.completed, 0);
        assert_eq!(result.failed, 0, "no connection may be attempted for an empty retrieve");
    }

    // ── Parallel associations ────────────────────────────────────────────────

    /// A C-STORE SCP destination for the parallel-delivery tests. Serves every
    /// association on a thread of its own, answering each C-STORE-RQ after
    /// `delay`, and records how many associations were open at once. Rejects
    /// every association after the first `accept` of them.
    struct Dest {
        port: u16,
        received: Arc<Mutex<usize>>,
        opened: Arc<AtomicUsize>,
        max_open: Arc<AtomicUsize>,
        rejected: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: std::thread::JoinHandle<()>,
    }

    /// Associations a `Dest` accepts and then drops: `count` of them after the
    /// first `keep`, each once it answered `stores` C-STOREs.
    #[derive(Clone, Copy)]
    struct Drops {
        keep: usize,
        count: usize,
        stores: usize,
    }

    impl Dest {
        fn start(delay: Duration, accept: usize) -> Self {
            Self::start_with(delay, accept, Drops { keep: usize::MAX, count: 0, stores: 0 })
        }

        fn start_with(delay: Duration, accept: usize, drops: Drops) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let received = Arc::new(Mutex::new(0usize));
            let opened = Arc::new(AtomicUsize::new(0));
            let max_open = Arc::new(AtomicUsize::new(0));
            let rejected = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));

            let (r, o, m, rj, s) = (received.clone(), opened.clone(), max_open.clone(), rejected.clone(), stop.clone());
            let handle = std::thread::spawn(move || {
                let open = Arc::new(AtomicUsize::new(0));
                let mut sessions = Vec::new();
                while !s.load(Ordering::Relaxed) {
                    let Ok((stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    if o.load(Ordering::SeqCst) >= accept {
                        rj.fetch_add(1, Ordering::SeqCst);
                        reject_association(stream);
                        continue;
                    }
                    let index = o.fetch_add(1, Ordering::SeqCst);
                    let dropped = index >= drops.keep && index - drops.keep < drops.count;
                    let limit = if dropped { drops.stores } else { usize::MAX };
                    let (r, m, open) = (r.clone(), m.clone(), open.clone());
                    sessions.push(std::thread::spawn(move || {
                        let mut assoc = establish_dest(stream);
                        m.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        answer_cstores_up_to(&mut assoc, &r, delay, limit);
                        open.fetch_sub(1, Ordering::SeqCst);
                    }));
                }
                for session in sessions {
                    session.join().unwrap();
                }
            });
            Self { port, received, opened, max_open, rejected, stop, handle }
        }

        fn delivery(&self, associations: usize) -> PushDelivery {
            self.delivery_via(associations, test_gateway())
        }

        fn delivery_via(&self, associations: usize, gateway: Arc<GatewayState>) -> PushDelivery {
            PushDelivery::DimseCStore {
                cfg: dest_cfg(self.port),
                gateway,
                move_originator: None,
                dest_aet: "DEST-SCP".to_string(),
                dest_addr: format!("127.0.0.1:{}", self.port),
                associations,
            }
        }

        /// Stop accepting and wait for every session to end.
        fn finish(self) -> (usize, usize, usize, usize) {
            self.stop.store(true, Ordering::Relaxed);
            self.handle.join().unwrap();
            (
                *self.received.lock().unwrap(),
                self.opened.load(Ordering::SeqCst),
                self.max_open.load(Ordering::SeqCst),
                self.rejected.load(Ordering::SeqCst),
            )
        }
    }

    /// Answer the A-ASSOCIATE-RQ with a permanent A-ASSOCIATE-RJ.
    fn reject_association(mut stream: std::net::TcpStream) {
        let mut rq = [0u8; 16384];
        let _ = stream.read(&mut rq);
        let rj = AssociationRJ {
            result: AssociationRJResult::Permanent,
            source: AssociationRJSource::ServiceUser(AssociationRJServiceUserReason::NoReasonGiven),
        };
        write_pdu(&mut stream, &Pdu::AssociationRJ(rj)).unwrap();
    }

    /// A backend whose retrieve yields `n` CT instances at once.
    fn backend_with(n: usize, inventory: Option<ScopeInventory>) -> Backend {
        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(n.max(1));
        for i in 0..n {
            tx.try_send(Ok(ct_instance(&format!("1.2.3.4.{i}")))).unwrap();
        }
        let backend = stream_backend(Some(rx));
        match backend {
            Backend::Test { echo_ok, find_result, find_fail, retrieve_result, store_calls, retrieve_stream, retrieve_options, .. } =>
                Backend::Test { echo_ok, find_result, find_fail, retrieve_result, store_calls, retrieve_stream, retrieve_options, inventory },
            _ => unreachable!(),
        }
    }

    async fn push(backend: &Backend, delivery: PushDelivery, on_progress: impl FnMut(SendResult) + Send) -> SendResult {
        tokio::time::timeout(
            Duration::from_secs(20),
            execute_push(backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, on_progress),
        )
        .await
        .expect("delivery hung")
    }

    /// Instances queuing up open more associations, never more than allowed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_move_delivers_over_parallel_associations() {
        let dest = Dest::start(Duration::from_millis(50), usize::MAX);
        let result = push(&backend_with(12, None), dest.delivery(3), |_| {}).await;

        assert_eq!((result.completed, result.failed), (12, 0));
        let (received, _, max_open, _) = dest.finish();
        assert_eq!(received, 12);
        assert!((2..=3).contains(&max_open), "{max_open} associations were open at once");
    }

    /// Extra associations open only while instances queue up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_one_instance_move_opens_one_association() {
        let dest = Dest::start(Duration::ZERO, usize::MAX);
        let result = push(&backend_with(1, None), dest.delivery(5), |_| {}).await;

        assert_eq!((result.completed, result.failed), (1, 0));
        let (received, opened, _, _) = dest.finish();
        assert_eq!((received, opened), (1, 1));
    }

    /// A destination that takes one association only still gets every
    /// instance, over that one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_extra_association_leaves_the_move_on_the_first() {
        let dest = Dest::start(Duration::from_millis(20), 1);
        let result = push(&backend_with(10, None), dest.delivery(3), |_| {}).await;

        assert_eq!((result.completed, result.failed), (10, 0));
        let (received, opened, _, rejected) = dest.finish();
        assert_eq!((received, opened), (10, 1));
        assert!(rejected >= 1, "an extra association was never attempted");
    }

    /// A destination that accepts extra associations but drops each on its
    /// first C-STORE loses no instance, and gets no more extra associations
    /// after the first one it dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_extra_association_dropped_on_its_first_cstore_loses_no_instance() {
        let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: usize::MAX, stores: 0 });
        let result = push(&backend_with(10, None), dest.delivery(5), |_| {}).await;

        assert_eq!((result.completed, result.failed), (10, 0));
        let (received, opened, _, _) = dest.finish();
        assert_eq!(received, 10);
        // One extra may already be connecting when the first is dropped.
        assert!((2..=3).contains(&opened), "{opened} associations were opened");
    }

    /// An audited move counts every instance once on each leg, retries
    /// included, and begins the study once on the destination leg.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_audited_move_counts_each_instance_once_despite_retries() {
        use crate::audit::{context::{AuditContext, Parties}, Actor, AuditSink, EventKind, Outcome};

        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(10);
        let mut header = InMemDicomObject::new_empty();
        header.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
        header.put(DataElement::new(STUDY_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3")));
        let dataset = crate::dimse::scp::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
        for i in 0..10 {
            let data = InstanceData { payload: bytes::Bytes::from(dataset.clone()).into(), ..ct_instance(&format!("1.2.3.4.{i}")) };
            tx.try_send(Ok(data)).unwrap();
        }
        drop(tx);
        let backend = stream_backend(Some(rx));

        let (sink, mut events) = AuditSink::channel(64);
        let ctx = AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None));
        let caller = Actor::dicom_node("WS01", None, None);
        let pacs = Actor::dicom_node("PACS", None, None);
        let audit = Parties::new(&ctx, caller, Some(pacs), None).outbound(Some(Actor::dicom_node("DEST-SCP", None, None)));
        drop(ctx);

        let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: usize::MAX, stores: 0 });
        let result = tokio::time::timeout(
            Duration::from_secs(20),
            execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", dest.delivery(5), None, &OpMeter::start(), Some(audit), |_| {}),
        )
        .await
        .expect("delivery hung");
        assert_eq!((result.completed, result.failed), (10, 0));
        dest.finish();

        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        let begins = events.iter().filter(|e| matches!(e.kind, EventKind::BeginTransferring { .. })).count();
        assert_eq!(begins, 1);
        let counts: Vec<(Outcome, u32)> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::InstancesTransferred { outcome, studies, .. } => Some((*outcome, studies[0].sop_classes[CT_STORAGE])),
                _ => None,
            })
            .collect();
        assert_eq!(counts, [(Outcome::Success, 10), (Outcome::Success, 10)], "destination leg, then backend leg");
    }

    /// SEND-RS delivery by STOW-RS: a refused instance fails the destination
    /// leg only; both were retrieved.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_audited_stow_delivery_records_what_the_destination_refused() {
        use crate::audit::{context::{url_node, AuditContext, Parties}, Actor, AuditSink, EventKind, Outcome};
        use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).up_to_n_times(1).mount(&server).await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(400)).mount(&server).await;

        let mut header = InMemDicomObject::new_empty();
        header.put(DataElement::new(STUDY_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3")));
        let dataset = crate::dimse::scp::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(2);
        for sop in ["1.2.3.4.1", "1.2.3.4.2"] {
            tx.try_send(Ok(InstanceData { payload: bytes::Bytes::from(dataset.clone()).into(), ..ct_instance(sop) })).unwrap();
        }
        drop(tx);

        let (sink, mut events) = AuditSink::channel(16);
        let ctx = AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None));
        let audit = Parties::new(&ctx, Actor::http_client("10.0.0.7".into(), None), Some(Actor::dicom_node("PACS", None, None)), None)
            .outbound(Some(url_node(&server.uri())));
        drop(ctx);
        let delivery = PushDelivery::StowRs { client: StowClient::new_with_base_url(&server.uri()).unwrap() };
        let result = execute_push(
            &stream_backend(Some(rx)), &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), Some(audit), |_| {},
        )
        .await;
        assert_eq!((result.completed, result.failed), (1, 1));

        let outcomes: Vec<Outcome> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|e| match e.kind {
                EventKind::InstancesTransferred { outcome, .. } => Some(outcome),
                _ => None,
            })
            .collect();
        assert_eq!(outcomes, [Outcome::MinorFailure, Outcome::Success], "destination leg, then backend leg");
    }

    /// An instance lost to an extra association breaking later in the move is
    /// delivered over another association.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_instance_on_an_association_lost_mid_move_is_retried() {
        let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: 1, stores: 2 });
        let result = push(&backend_with(12, None), dest.delivery(3), |_| {}).await;

        assert_eq!((result.completed, result.failed), (12, 0));
        let (received, opened, _, _) = dest.finish();
        assert_eq!(received, 12);
        assert!(opened >= 2, "no extra association was opened");
    }

    /// An instance is retried once only: with every association dropped on
    /// its first C-STORE, the move ends with every instance failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_destination_dropping_every_association_fails_the_move() {
        let dest = Dest::start_with(Duration::ZERO, usize::MAX, Drops { keep: 0, count: usize::MAX, stores: 0 });
        let result = push(&backend_with(6, None), dest.delivery(3), |_| {}).await;

        assert_eq!((result.completed, result.failed), (0, 6));
        assert_eq!(result.failed_uids.len(), 6);
        let (received, _, _, _) = dest.finish();
        assert_eq!(received, 0);
    }

    /// Every association to the destination is timed for the Performance tab
    /// as an outbound one — the one that carried the move and each extra one
    /// refused — and none as an association a peer opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn delivery_associations_are_recorded_as_outbound() {
        let dest = Dest::start(Duration::from_millis(20), 1);
        let gateway = test_gateway();
        let result = push(&backend_with(10, None), dest.delivery_via(3, Arc::clone(&gateway)), |_| {}).await;
        assert_eq!((result.completed, result.failed), (10, 0));
        let (_, _, _, rejected) = dest.finish();

        let report = gateway.perf.report(0, 0, 0);
        assert!(report.assocs.iter().all(|a| a.direction == "out" && a.peer_aet == "DEST-SCP"));
        let (carried, refused): (Vec<_>, Vec<_>) = report.assocs.iter().partition(|a| a.outcome == "released");
        assert_eq!(carried.len(), 1);
        assert_eq!((carried[0].ops, carried[0].instances), (10, 10));
        assert!(carried[0].setup_us.is_some());
        assert_eq!(refused.len(), rejected);
        assert!(refused.iter().all(|a| a.outcome == "negotiation_failed" && a.setup_us.is_none()));

        let (inbound, outbound) = (&report.assoc_summary.total, &report.out_assoc_summary.total);
        assert_eq!((inbound.released, inbound.failed), (0, 0));
        assert_eq!((outbound.released, outbound.failed as usize), (1, rejected));
    }

    /// Without the first association nothing is delivered, and every instance
    /// counts as failed — those queued as well as those still to come.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_first_association_fails_every_instance() {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{port}"),
            associations: 2,
        };
        let result = push(&backend_with(6, None), delivery, |_| {}).await;

        assert_eq!((result.completed, result.failed), (0, 6));
        assert_eq!(result.failed_uids.len(), 6);
    }

    /// Progress reaches the caller once per instance, and counts the
    /// remaining sub-operations down from the total the backend listed.
    #[tokio::test(flavor = "multi_thread")]
    async fn progress_counts_down_from_the_listed_total() {
        let dest = Dest::start(Duration::from_millis(10), usize::MAX);
        let inventory = ScopeInventory { sop_classes: vec![CT_STORAGE.to_string()], instances: 4 };
        let mut seen = Vec::new();
        let result = push(&backend_with(4, Some(inventory)), dest.delivery(2), |r| {
            seen.push((r.remaining, r.completed, r.failed));
        }).await;
        dest.finish();

        assert_eq!((result.completed, result.failed, result.remaining), (4, 0, 0));
        assert_eq!(seen, vec![(3, 1, 0), (2, 2, 0), (1, 3, 0), (0, 4, 0)]);
    }

    // ── Transfer syntaxes ────────────────────────────────────────────────────

    /// A destination accepting only Implicit VR LE — the one syntax every
    /// storage SCP must support — still gets an instance the backend holds in
    /// Explicit VR LE: Implicit VR LE is proposed as an alternative and the
    /// instance transcoded to it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_implicit_only_destination_gets_the_instance_transcoded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(0usize));
        let count = Arc::clone(&received);
        let dest = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut assoc = ServerAssociationOptions::new()
                .ae_title("DEST-SCP")
                .accept_any()
                .with_abstract_syntax(CT_STORAGE)
                .with_transfer_syntax(IMPLICIT_VR_LE)
                .establish(stream)
                .unwrap();
            answer_cstores(&mut assoc, &count, Duration::ZERO);
        });

        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from(CT_STORAGE)));
        obj.put(DataElement::new(SOP_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3.4.100")));
        let explicit = InstanceData {
            transfer_syntax: EXPLICIT_VR_LE.to_string(),
            payload: Payload::Memory(encode_dataset(&obj, EXPLICIT_VR_LE).unwrap().into()),
            ..ct_instance("1.2.3.4.100")
        };
        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
        tx.send(Ok(explicit)).await.unwrap();
        drop(tx);

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{port}"),
            associations: 1,
        };
        let result = push(&stream_backend(Some(rx)), delivery, |_| {}).await;

        assert_eq!((result.completed, result.failed), (1, 0));
        dest.join().unwrap();
        assert_eq!(*received.lock().unwrap(), 1);
    }

    /// Plan 49: an RLE-stored binary SEG reaches a destination that accepts
    /// only Implicit VR LE, decoded, instead of failing its sub-operation.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_implicit_only_destination_gets_an_rle_seg_decoded() {
        const SEG_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.66.4";
        const RLE: &str = "1.2.840.10008.1.2.5";

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(0usize));
        let count = Arc::clone(&received);
        let dest = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut assoc = ServerAssociationOptions::new()
                .ae_title("DEST-SCP")
                .accept_any()
                .with_abstract_syntax(SEG_STORAGE)
                .with_transfer_syntax(IMPLICIT_VR_LE)
                .establish(stream)
                .unwrap();
            answer_cstores(&mut assoc, &count, Duration::ZERO);
        });

        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from(SEG_STORAGE)));
        obj.put(DataElement::new(SOP_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3.4.101")));
        for (tag, value) in [
            (Tag(0x0028, 0x0002), 1u16), (Tag(0x0028, 0x0010), 3), (Tag(0x0028, 0x0011), 5),
            (Tag(0x0028, 0x0100), 1), (Tag(0x0028, 0x0101), 1), (Tag(0x0028, 0x0102), 0),
        ] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
        }
        obj.put(DataElement::new(Tag(0x0028, 0x0008), VR::IS, PrimitiveValue::from("2")));
        obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OB, PrimitiveValue::from(vec![0xA5u8, 0x5A, 0x3C, 0x0F])));
        let explicit = encode_dataset(&obj, EXPLICIT_VR_LE).unwrap();
        let rle = crate::dimse::scp::pdu::transcode_dataset(explicit.into(), EXPLICIT_VR_LE, RLE).unwrap();
        let instance = InstanceData {
            sop_class_uid: SEG_STORAGE.to_string(),
            sop_instance_uid: "1.2.3.4.101".to_string(),
            transfer_syntax: RLE.to_string(),
            payload: Payload::Memory(rle),
        };
        let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
        tx.send(Ok(instance)).await.unwrap();
        drop(tx);

        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{port}"),
            associations: 1,
        };
        let result = push(&stream_backend(Some(rx)), delivery, |_| {}).await;

        assert_eq!((result.completed, result.failed), (1, 0));
        dest.join().unwrap();
        assert_eq!(*received.lock().unwrap(), 1);
    }

    // ── SOP-class listing ────────────────────────────────────────────────────

    /// The SOP-class listing runs while the first instance downloads, not
    /// after it: this DICOMweb server holds back its WADO-RS response until
    /// the QIDO-RS listing request has arrived, so a listing that waited for
    /// the first instance would never be sent and the move would hang.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sop_class_listing_runs_while_the_first_instance_downloads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const BOUNDARY: &str = "listing_gate";
        let meta = dicom_object::FileMetaTableBuilder::new()
            .media_storage_sop_class_uid(CT_STORAGE)
            .media_storage_sop_instance_uid("1.2.3.4.100")
            .transfer_syntax(EXPLICIT_VR_LE)
            .build()
            .unwrap();
        let mut part = Vec::new();
        dicom_object::FileDicomObject::new_empty_with_meta(meta).write_all(&mut part).unwrap();
        let mut wado_body = format!("--{BOUNDARY}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
        wado_body.extend_from_slice(&part);
        wado_body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
        let qido_body = format!(
            r#"[{{"00080016":{{"vr":"UI","Value":["{CT_STORAGE}"]}},"00080018":{{"vr":"UI","Value":["1.2.3.4.100"]}}}}]"#
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let listed = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (listed, qido_body, wado_body) = (Arc::clone(&listed), qido_body.clone(), wado_body.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        head.clear();
                        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => head.extend_from_slice(&buf[..n]),
                            }
                        }
                        let path = String::from_utf8_lossy(&head).split(' ').nth(1).unwrap_or("").to_string();
                        let (content_type, body) = if path.split('?').next().unwrap().ends_with("/instances") {
                            listed.notify_one();
                            ("application/dicom+json".to_string(), qido_body.clone().into_bytes())
                        } else {
                            listed.notified().await;
                            (format!("multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}"), wado_body.clone())
                        };
                        let rsp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        sock.write_all(rsp.as_bytes()).await.unwrap();
                        sock.write_all(&body).await.unwrap();
                    }
                });
            }
        });

        let cfg = crate::config::DicomWebConfig {
            base_url: format!("http://{addr}"),
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 4,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        let http = crate::dicomweb::client::build_http_client(&cfg).unwrap();
        let backend = Backend::DicomWeb {
            qido: Arc::new(crate::dicomweb::client::qido::QidoClient::with_client(&cfg, http.clone())),
            wado: Arc::new(crate::dicomweb::client::wado::WadoClient::with_client(&cfg, http.clone())),
            stow: Arc::new(StowClient::with_client(&cfg, http.clone())),
            http,
            retrieve_pool: crate::limits::FairPool::new(cfg.max_parallel_connections, cfg.acquire_timeout()),
            listings: Default::default(),
            cache: None,
            token: Arc::new(crate::backend::FallbackToken::new("dicomweb", None)),
            config: Arc::new(cfg),
        };

        let (dest_port, dest_count, dest_handle) = start_cstore_dest(1);
        let delivery = PushDelivery::DimseCStore {
            cfg: dest_cfg(dest_port),
            gateway: test_gateway(),
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{dest_port}"),
            associations: 1,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(15),
            execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
        )
        .await
        .expect("the listing waited for the first instance");

        assert_eq!((result.completed, result.failed), (1, 0));
        dest_handle.join().unwrap();
        assert_eq!(*dest_count.lock().unwrap(), 1);
    }
}
