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
//! Operation and association timing for the admin UI's Performance tab.
//!
//! An [`OpMeter`] travels with one request from the moment it starts arriving
//! until its last response byte has left, collecting how much of that time was
//! spent receiving, waiting on the backend and delivering. The finished
//! measurement lands in the [`PerfRecorder`] on [`GatewayState`], which keeps
//! the recent records and per-kind aggregates. What each field means is
//! spelled out in `src/doc/plan-20-performance-dashboard.md`.
//!
//! [`GatewayState`]: crate::tui::GatewayState

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use dicom_gateway::snapshot::{
    AssocRecordDto, AssocStatsDto, AssocSummaryDto, ArchivePhasesDto, BackendRequestDto,
    DicomWebMeansDto, DicomWebPhasesDto, OpRecordDto, OpRequestsDto, OpStatsDto, OpSummaryDto,
    PerfKindDto, PerfReportDto, RequestStatsDto, RequestSummaryDto, SopClassCountDto,
};
use futures_util::{Stream, StreamExt};

use crate::backend::InstanceId;

/// Recent operations kept for the table and the chart.
const MAX_OPS: usize = 1000;
/// Recent associations kept for their table.
const MAX_ASSOCS: usize = 500;
/// Length of the "recent" aggregate window, in one-minute slots.
const WINDOW_MINUTES: u64 = 5;

// ── Classification ────────────────────────────────────────────────────────────

/// What was measured. The declaration order is the order of the summary table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OpKind {
    CEcho,
    CFind,
    CGet,
    CMove,
    CStore,
    QidoStudies,
    QidoSeries,
    QidoInstances,
    WadoStudy,
    WadoSeries,
    WadoInstance,
    Stow,
    Delete,
    SendRs,
    Changes,
    Fhir,
}

impl OpKind {
    /// Every kind, in declaration order, so `ALL[kind.index()] == kind`.
    pub const ALL: [OpKind; 16] = [
        OpKind::CEcho,
        OpKind::CFind,
        OpKind::CGet,
        OpKind::CMove,
        OpKind::CStore,
        OpKind::QidoStudies,
        OpKind::QidoSeries,
        OpKind::QidoInstances,
        OpKind::WadoStudy,
        OpKind::WadoSeries,
        OpKind::WadoInstance,
        OpKind::Stow,
        OpKind::Delete,
        OpKind::SendRs,
        OpKind::Changes,
        OpKind::Fhir,
    ];

    fn index(self) -> usize {
        self as usize
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.id() == id)
    }

    pub fn id(self) -> &'static str {
        match self {
            OpKind::CEcho => "c_echo",
            OpKind::CFind => "c_find",
            OpKind::CGet => "c_get",
            OpKind::CMove => "c_move",
            OpKind::CStore => "c_store",
            OpKind::QidoStudies => "qido_studies",
            OpKind::QidoSeries => "qido_series",
            OpKind::QidoInstances => "qido_instances",
            OpKind::WadoStudy => "wado_study",
            OpKind::WadoSeries => "wado_series",
            OpKind::WadoInstance => "wado_instance",
            OpKind::Stow => "stow",
            OpKind::Delete => "delete",
            OpKind::SendRs => "send_rs",
            OpKind::Changes => "changes",
            OpKind::Fhir => "fhir",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            OpKind::CEcho => "C-ECHO",
            OpKind::CFind => "C-FIND",
            OpKind::CGet => "C-GET",
            OpKind::CMove => "C-MOVE",
            OpKind::CStore => "C-STORE",
            OpKind::QidoStudies => "QIDO-RS studies",
            OpKind::QidoSeries => "QIDO-RS series",
            OpKind::QidoInstances => "QIDO-RS instances",
            OpKind::WadoStudy => "WADO-RS study",
            OpKind::WadoSeries => "WADO-RS series",
            OpKind::WadoInstance => "WADO-RS instance",
            OpKind::Stow => "STOW-RS",
            OpKind::Delete => "DELETE",
            OpKind::SendRs => "SEND-RS",
            OpKind::Changes => "Changes feed",
            OpKind::Fhir => "FHIR",
        }
    }

    /// Frontend the request arrived on: `dimse`, `dicomweb` or `fhir`.
    pub fn protocol(self) -> &'static str {
        match self {
            OpKind::CEcho | OpKind::CFind | OpKind::CGet | OpKind::CMove | OpKind::CStore => "dimse",
            OpKind::Fhir => "fhir",
            _ => "dicomweb",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// Partly done: sub-operations failed, or a STOW-RS stored only some parts.
    Warning,
    Failure,
    /// The requester went away before the response was complete.
    Aborted,
}

impl Outcome {
    /// Classify a final DIMSE status (PS3.7 Annex C).
    pub fn from_dimse_status(status: u16) -> Self {
        match status {
            0x0000 => Outcome::Success,
            0x0001 | 0x0107 | 0x0116 => Outcome::Warning,
            s if s & 0xF000 == 0xB000 => Outcome::Warning,
            _ => Outcome::Failure,
        }
    }

    /// Classify an HTTP status. STOW-RS answers 202 when only some instances
    /// were stored, which is a partial success rather than an acceptance.
    pub fn from_http_status(status: u16, kind: OpKind) -> Self {
        match status {
            202 if kind == OpKind::Stow => Outcome::Warning,
            200..=299 => Outcome::Success,
            _ => Outcome::Failure,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Warning => "warning",
            Outcome::Failure => "failure",
            Outcome::Aborted => "aborted",
        }
    }

    fn completed(self) -> bool {
        matches!(self, Outcome::Success | Outcome::Warning)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssocOutcome {
    /// A-RELEASE from the peer — or, outbound, answered by it.
    Released,
    /// A-ABORT from the peer.
    PeerAborted,
    /// The gateway aborted after a receive error.
    Aborted,
    /// No inbound data within the idle window.
    IdleTimeout,
    /// Established, then aborted because the caller is not in `allowed_callers`.
    Refused,
    /// Turned away with A-ASSOCIATE-RJ (transient, local limit exceeded)
    /// because `max_associations` or the per-peer cap was reached.
    LimitReached,
    /// A-ASSOCIATE never completed (rejected, TLS failure, garbage).
    NegotiationFailed,
    /// Outbound: the peer kept answering A-ASSOCIATE-RJ (transient) — at its
    /// association limit — until the gateway gave up.
    PeerBusy,
}

impl AssocOutcome {
    fn id(self) -> &'static str {
        match self {
            AssocOutcome::Released => "released",
            AssocOutcome::PeerAborted => "peer_aborted",
            AssocOutcome::Aborted => "aborted",
            AssocOutcome::IdleTimeout => "idle_timeout",
            AssocOutcome::Refused => "refused",
            AssocOutcome::LimitReached => "limit_reached",
            AssocOutcome::NegotiationFailed => "negotiation_failed",
            AssocOutcome::PeerBusy => "peer_busy",
        }
    }
}

// ── Meter ─────────────────────────────────────────────────────────────────────

const UNSET: u64 = u64::MAX;

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(UNSET - 1).min(UNSET - 1)
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// Timing for one operation in flight.
///
/// Atomics behind an `Arc`, so it can be cloned into a response body or a
/// spawned task and updated from wherever the work happens without a lock.
#[derive(Clone)]
pub struct OpMeter(Arc<MeterInner>);

struct MeterInner {
    started: Instant,
    started_wall: SystemTime,
    receive_us: AtomicU64,
    backend_us: AtomicU64,
    delivery_us: AtomicU64,
    first_us: AtomicU64,
    instances: AtomicU64,
    bytes: AtomicU64,
    failed: AtomicBool,
    details: Mutex<Details>,
    /// Per [`Phase`]: the archive's phases (see [`ArchivePhases`]) and the
    /// DICOMweb backend's (see [`BackendRequest`]).
    phase_us: [AtomicU64; Phase::COUNT],
    /// Per [`Phase`]: the spans open right now, of work that may run several
    /// at once — see [`OpMeter::open_span`].
    phase_open: [OpenSpans; Phase::COUNT],
    /// Result ready, waiting for the operation's task to pick it up — see
    /// [`OpMeter::backend`].
    resume_us: AtomicU64,
    /// Deliveries in progress — see [`OpMeter::delivery`].
    delivery_open: OpenDeliveries,
    /// Reads of file-backed instances made while they were being sent — also
    /// in `file_us` and `backend_us`, and taken out of the delivery around them.
    streamed_us: AtomicU64,
    /// When the archive last handed a result over that nobody has picked up
    /// yet, in microseconds since `started`; `UNSET` when there is none.
    handoff_at: AtomicU64,
    /// When a pickup was last counted, same clock — nothing before it is
    /// counted twice.
    resumed_at: AtomicU64,
    /// The archive timed work for this operation, so the phases mean something
    /// even when they are zero.
    phased: AtomicBool,
    /// DICOMweb backend requests made for this operation — see
    /// [`BackendRequest`]. Counted whether or not a row is kept.
    requests: AtomicU64,
    retries: AtomicU64,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    /// The DICOMweb backend timed a request for this operation: the
    /// counterpart of `phased`.
    relayed: AtomicBool,
    /// Finished requests, for the summary and the detail view.
    request_log: Mutex<RequestLog>,
}

/// What an operation was about, for its detail view.
#[derive(Clone, Debug, Default)]
struct Details {
    study_uid: Option<String>,
    series_uid: Option<String>,
    /// The instance the request named.
    requested_instance: Option<String>,
    /// The first instance moved — named in the detail view only when it turns
    /// out to have been the only one.
    first_instance: Option<String>,
    /// Distinct SOP classes moved, first seen first, with their counts.
    sop_classes: Vec<(String, u64)>,
}

/// Enough for any real study; a pathological one stops adding classes, never
/// counting instances.
const MAX_SOP_CLASSES: usize = 32;

/// A UID worth showing: not blank, and not a wildcard or a list — C-FIND
/// identifiers carry empty return keys and matching patterns.
fn uid_value(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.contains(['*', '?', '\\']))
        .map(str::to_string)
}

fn sop_class_name(uid: &str) -> String {
    use dicom_core::dictionary::UidDictionary;
    use dicom_dictionary_std::StandardSopClassDictionary;

    StandardSopClassDictionary
        .by_uid(uid)
        .map(|entry| entry.name.to_string())
        .unwrap_or_default()
}

impl OpMeter {
    pub fn start() -> Self {
        Self::started_at(Instant::now())
    }

    /// A meter whose clock started earlier — at a DIMSE message's first PDU.
    pub fn started_at(started: Instant) -> Self {
        let started_wall = SystemTime::now()
            .checked_sub(started.elapsed())
            .unwrap_or_else(SystemTime::now);
        Self(Arc::new(MeterInner {
            started,
            started_wall,
            receive_us: AtomicU64::new(0),
            backend_us: AtomicU64::new(0),
            delivery_us: AtomicU64::new(0),
            first_us: AtomicU64::new(UNSET),
            instances: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            details: Mutex::new(Details::default()),
            phase_us: std::array::from_fn(|_| AtomicU64::new(0)),
            phase_open: std::array::from_fn(|_| OpenSpans::default()),
            resume_us: AtomicU64::new(0),
            delivery_open: OpenDeliveries::default(),
            streamed_us: AtomicU64::new(0),
            handoff_at: AtomicU64::new(UNSET),
            resumed_at: AtomicU64::new(0),
            phased: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            bytes_in: AtomicU64::new(0),
            bytes_out: AtomicU64::new(0),
            relayed: AtomicBool::new(false),
            request_log: Mutex::new(RequestLog::default()),
        }))
    }

    pub fn elapsed(&self) -> Duration {
        self.0.started.elapsed()
    }

    pub fn add_receive(&self, d: Duration) {
        self.0.receive_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    pub fn add_backend(&self, d: Duration) {
        self.0.backend_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    pub fn add_delivery(&self, d: Duration) {
        self.0.delivery_us.fetch_add(micros(d), Ordering::Relaxed);
    }

    /// Await `fut`, counting the wait as backend time.
    ///
    /// While `fut` runs this meter is also the one [`ArchivePhases::current`]
    /// finds, so the archive can time its own phases for this operation.
    ///
    /// If the archive handed a result over through a channel while this call
    /// waited, the time from that handoff until the wait ended is counted as
    /// its pickup — see [`ArchivePhases::handoff`].
    pub async fn backend<F: Future>(&self, fut: F) -> F::Output {
        let t = Instant::now();
        let waiting_since = micros(self.elapsed());
        let out = BACKEND_METER.scope(self.clone(), fut).await;
        let handoff = self.0.handoff_at.swap(UNSET, Ordering::Relaxed);
        if handoff != UNSET {
            let from = handoff
                .max(waiting_since)
                .max(self.0.resumed_at.load(Ordering::Relaxed));
            self.add_resume(from);
        }
        self.add_backend(t.elapsed());
        out
    }

    /// Await `fut` with this meter current, as [`Self::backend`] does, but
    /// without counting the wait as backend time: for backend work that runs
    /// beside the operation's metered wait rather than as part of it, such as
    /// a C-MOVE's SOP-class listing polled alongside its first download.
    pub async fn scoped<F: Future>(&self, fut: F) -> F::Output {
        BACKEND_METER.scope(self.clone(), fut).await
    }

    /// Start a span of `phase` work; dropping the returned [`Span`] ends it.
    ///
    /// Only the time during which at least one span of the phase is open is
    /// counted, so work running several at once — a retrieve reads a few files
    /// in parallel — adds up to the wall time it covers, not to the sum of its
    /// durations, and stays part of the backend wait it overlaps.
    fn open_span(&self, phase: Phase) -> Span {
        let mut spans = self.0.phase_open[phase as usize].0.lock().unwrap_or_else(PoisonError::into_inner);
        if spans.0 == 0 {
            spans.1 = micros(self.elapsed());
        }
        spans.0 += 1;
        Span { meter: self.clone(), phase }
    }

    fn close_span(&self, phase: Phase) {
        let mut spans = self.0.phase_open[phase as usize].0.lock().unwrap_or_else(PoisonError::into_inner);
        spans.0 -= 1;
        if spans.0 == 0 {
            self.0.phase_us[phase as usize]
                .fetch_add(micros(self.elapsed()).saturating_sub(spans.1), Ordering::Relaxed);
        }
    }

    fn phase_total(&self, phase: Phase) -> u64 {
        self.0.phase_us[phase as usize].load(Ordering::Relaxed)
    }

    /// A result is about to be passed on — see [`handoff`].
    fn hand_off(&self) {
        let _ = self.0.handoff_at.compare_exchange(
            UNSET,
            micros(self.elapsed()),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    /// Count the time from `since_us` (on this meter's clock) until now as the
    /// wait for the awaiting task to pick up a backend result.
    fn add_resume(&self, since_us: u64) {
        let now = micros(self.elapsed());
        self.0
            .resume_us
            .fetch_add(now.saturating_sub(since_us), Ordering::Relaxed);
        self.0.resumed_at.store(now, Ordering::Relaxed);
    }

    /// Run blocking `f`, counting it as delivery time — less the reads of a
    /// file-backed instance it made while sending, which
    /// [`ArchivePhases::streamed_read`] counts as backend time instead.
    ///
    /// Deliveries running at once — a C-MOVE sending over several
    /// associations — count the wall time they cover, not the sum of their
    /// durations, as the archive phases do (see [`Self::open_span`]).
    pub fn delivery<T>(&self, f: impl FnOnce() -> T) -> T {
        let _span = self.open_delivery();
        f()
    }

    /// Await `fut`, counting the wait as delivery time, less streamed reads as
    /// in [`Self::delivery`].
    pub async fn delivery_async<F: Future>(&self, fut: F) -> F::Output {
        let _span = self.open_delivery();
        fut.await
    }

    fn open_delivery(&self) -> DeliverySpan<'_> {
        let mut open = self.0.delivery_open.0.lock().unwrap_or_else(PoisonError::into_inner);
        if open.0 == 0 {
            open.1 = micros(self.elapsed());
            open.2 = self.0.streamed_us.load(Ordering::Relaxed);
        }
        open.0 += 1;
        DeliverySpan(self)
    }

    fn close_delivery(&self) {
        let mut open = self.0.delivery_open.0.lock().unwrap_or_else(PoisonError::into_inner);
        open.0 -= 1;
        if open.0 == 0 {
            let covered = micros(self.elapsed()).saturating_sub(open.1);
            let read = self.0.streamed_us.load(Ordering::Relaxed).saturating_sub(open.2);
            self.0.delivery_us.fetch_add(covered.saturating_sub(read), Ordering::Relaxed);
        }
    }

    /// The response was cut short after its status had gone out — a WADO-RS
    /// stream truncated mid-way still reads 200, but did not succeed.
    pub fn fail(&self) {
        self.0.failed.store(true, Ordering::Relaxed);
    }

    fn details(&self) -> std::sync::MutexGuard<'_, Details> {
        self.0.details.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The study, series or instance the request named. Blank keys and
    /// wildcards are not a scope and are ignored.
    pub fn scope(&self, study: Option<&str>, series: Option<&str>, instance: Option<&str>) {
        let mut details = self.details();
        if let Some(uid) = uid_value(study) {
            details.study_uid = Some(uid);
        }
        if let Some(uid) = uid_value(series) {
            details.series_uid = Some(uid);
        }
        if let Some(uid) = uid_value(instance) {
            details.requested_instance = Some(uid);
        }
    }

    /// [`Self::scope`] from a retrieve scope.
    pub fn scope_id(&self, id: &InstanceId) {
        match id {
            InstanceId::Study { study_uid } => self.scope(Some(study_uid), None, None),
            InstanceId::Series { study_uid, series_uid } => {
                self.scope(Some(study_uid), Some(series_uid), None)
            }
            InstanceId::Instance { study_uid, series_uid, sop_uid } => {
                self.scope(Some(study_uid), Some(series_uid), Some(sop_uid))
            }
        }
    }

    /// One instance received or delivered: counts it and notes its SOP class.
    /// Its bytes are counted separately, by whatever sees the payload go by.
    pub fn instance(&self, sop_class_uid: &str, sop_instance_uid: &str) {
        self.instances(1);
        let mut details = self.details();
        if details.first_instance.is_none() {
            details.first_instance = Some(sop_instance_uid.to_string());
        }
        match details.sop_classes.iter().position(|(uid, _)| uid == sop_class_uid) {
            Some(i) => details.sop_classes[i].1 += 1,
            None if details.sop_classes.len() < MAX_SOP_CLASSES => {
                details.sop_classes.push((sop_class_uid.to_string(), 1));
            }
            None => {}
        }
    }

    /// Mark the first result as delivered. Only the first call counts.
    pub fn first(&self) {
        let us = micros(self.elapsed());
        let _ = self
            .0
            .first_us
            .compare_exchange(UNSET, us, Ordering::Relaxed, Ordering::Relaxed);
    }

    pub fn instances(&self, n: u64) {
        self.0.instances.fetch_add(n, Ordering::Relaxed);
    }

    pub fn bytes(&self, n: u64) {
        self.0.bytes.fetch_add(n, Ordering::Relaxed);
    }

    /// Backend requests filed so far and not yet taken by the recorder.
    #[cfg(test)]
    pub fn finished_requests(&self) -> usize {
        self.0.request_log.lock().unwrap_or_else(PoisonError::into_inner).samples.len()
    }

    fn instance_count(&self) -> u64 {
        self.0.instances.load(Ordering::Relaxed)
    }

    fn byte_count(&self) -> u64 {
        self.0.bytes.load(Ordering::Relaxed)
    }
}

// ── Archive phases ────────────────────────────────────────────────────────────

tokio::task_local! {
    /// The meter whose backend call is being awaited — see [`OpMeter::backend`].
    static BACKEND_METER: OpMeter;
}

/// Run `fut` with the meter current now — the one of the backend call being
/// awaited — current, wherever it is polled: for a task the backend spawns,
/// which would otherwise lose it. Outside a metered call it runs untimed.
pub fn carry<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let meter = BACKEND_METER.try_with(OpMeter::clone).ok();
    async move {
        match meter {
            Some(meter) => BACKEND_METER.scope(meter, fut).await,
            None => fut.await,
        }
    }
}

/// A backend task running beside the operation is about to pass a result on:
/// sent into a channel the operation reads, or that channel closed. The
/// operation's next backend wait counts from here until it ends as pickup
/// time. Only the oldest handoff not yet picked up is kept: a result sent
/// while an earlier one still waits is received without waiting.
///
/// Uses the current meter — see [`carry`]; [`ArchivePhases::handoff`] is the
/// same for the archive's blocking threads, which have none.
pub fn handoff() {
    if let Ok(meter) = BACKEND_METER.try_with(OpMeter::clone) {
        meter.hand_off();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    // The local archive.
    Db,
    File,
    /// A blocking task waiting for a worker thread.
    Queue,
    // The DICOMweb backend.
    /// A parallel download waiting for a connection from the retrieve pool.
    Pool,
    /// An attempt sent, waiting for the response headers.
    Server,
    /// A STOW-RS body being sent.
    Upload,
    /// Waiting for the next chunk of a response body.
    Download,
    /// A QIDO-RS answer being parsed.
    Decode,
    /// Backing off after a 503 or 429.
    Retry,
}

impl Phase {
    const COUNT: usize = Phase::Retry as usize + 1;
}

/// Spans of one phase open right now, and when the first of them opened (in
/// microseconds on the meter's clock).
#[derive(Default)]
struct OpenSpans(Mutex<(u32, u64)>);

/// An open span of phase work — see [`OpMeter::open_span`].
struct Span {
    meter: OpMeter,
    phase: Phase,
}

impl Drop for Span {
    fn drop(&mut self) {
        self.meter.close_span(self.phase);
    }
}

/// Deliveries open right now, when the first of them opened (in microseconds
/// on the meter's clock), and the streamed reads counted by then.
#[derive(Default)]
struct OpenDeliveries(Mutex<(u32, u64, u64)>);

/// An open delivery — see [`OpMeter::delivery`].
struct DeliverySpan<'a>(&'a OpMeter);

impl Drop for DeliverySpan<'_> {
    fn drop(&mut self) {
        self.0.close_delivery();
    }
}

/// The local archive's timing of its own work for one operation: database,
/// files, how long its blocking tasks waited for a worker thread, and how long
/// its finished results waited for the operation's task to pick them up.
///
/// The last two are both waits for a CPU: a thread wait on the archive's side,
/// a pickup (resume) on the gateway's async side.
///
/// Each phase is the wall time during which at least one piece of its work
/// was under way, so work the archive runs in parallel is not counted twice.
///
/// Taken from the backend call the operation is awaiting, so no meter has to
/// be threaded through the backend interface. Outside such a call — the
/// startup reconcile, tests — it times nothing.
#[derive(Clone, Default)]
pub struct ArchivePhases(Option<OpMeter>);

impl ArchivePhases {
    pub fn current() -> Self {
        let meter = BACKEND_METER.try_with(OpMeter::clone).ok();
        if let Some(meter) = &meter {
            meter.0.phased.store(true, Ordering::Relaxed);
        }
        Self(meter)
    }

    /// `tokio::task::spawn_blocking` for a task the caller awaits: notes how
    /// long `f` waited to start, and how long its result then waited until the
    /// awaiting task resumed.
    ///
    /// Both are where a machine with every core busy shows up: the work is
    /// ready, but no thread gets to run it. The task is spawned at once, as
    /// with tokio's own; only the pickup is timed when the result is awaited.
    pub fn spawn_blocking<F, T>(
        &self,
        f: F,
    ) -> impl Future<Output = Result<T, tokio::task::JoinError>> + use<F, T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let meter = self.0.clone();
        let task = self.spawn_detached(move || {
            let out = f();
            (out, meter.as_ref().map(|m| micros(m.elapsed())))
        });
        let meter = self.0.clone();
        async move {
            let (out, finished) = task.await?;
            if let (Some(meter), Some(finished)) = (meter, finished) {
                meter.add_resume(finished);
            }
            Ok(out)
        }
    }

    /// `tokio::task::spawn_blocking` for a task nobody awaits, such as a reader
    /// feeding a channel: notes only how long `f` waited to start. Call
    /// [`Self::handoff`] before each result it passes on.
    pub fn spawn_detached<F, T>(&self, f: F) -> tokio::task::JoinHandle<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let queued = self.0.as_ref().map(|meter| meter.open_span(Phase::Queue));
        tokio::task::spawn_blocking(move || {
            drop(queued);
            f()
        })
    }

    /// A result is about to be passed on — sent into a channel, or the channel
    /// closed. The operation's next backend wait counts from here until it
    /// ends as pickup time.
    ///
    /// Only the oldest handoff not yet picked up is kept: a result sent while
    /// an earlier one still waits is received without waiting.
    pub fn handoff(&self) {
        if let Some(meter) = &self.0 {
            meter.hand_off();
        }
    }

    /// Run `f` as database work.
    pub fn db<T>(&self, f: impl FnOnce() -> T) -> T {
        self.timed(Phase::Db, f)
    }

    /// Run `f` as file work.
    pub fn file<T>(&self, f: impl FnOnce() -> T) -> T {
        self.timed(Phase::File, f)
    }

    /// Run `f` as a read of a file-backed instance made while the instance is
    /// being sent, on whatever thread that happens: file work and backend
    /// time, as if it had been read up front. [`OpMeter::delivery`] leaves it
    /// out of the delivery it is part of; a WADO-RS response never counted it.
    pub fn streamed_read<T>(&self, f: impl FnOnce() -> T) -> T {
        let Some(meter) = &self.0 else { return f() };
        let t = Instant::now();
        let out = {
            let _span = meter.open_span(Phase::File);
            f()
        };
        // The delivery this read is taken out of waited for all of it.
        let us = micros(t.elapsed());
        for counter in [&meter.0.backend_us, &meter.0.streamed_us] {
            counter.fetch_add(us, Ordering::Relaxed);
        }
        out
    }

    fn timed<T>(&self, phase: Phase, f: impl FnOnce() -> T) -> T {
        let Some(meter) = &self.0 else { return f() };
        let _span = meter.open_span(phase);
        f()
    }
}

// ── DICOMweb backend requests ─────────────────────────────────────────────────

/// Request rows kept per operation: failed and retried ones first, then the
/// slowest.
const MAX_ROWS_PER_OP: usize = 50;
/// Request rows held across every operation in the ring; beyond it the oldest
/// operations lose theirs.
const MAX_HELD_ROWS: usize = 20_000;
/// Requests of one operation fed into the per-kind summary; beyond it only the
/// operation's counters grow.
const MAX_SAMPLES_PER_OP: usize = 20_000;
/// Longest request path kept for a row.
const MAX_PATH: usize = 1024;
/// Longest error text kept for a row.
const MAX_ERROR: usize = 200;

/// What a request to the DICOMweb backend was for. The declaration order is
/// the order of the summary table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RequestKind {
    Qido,
    Wado,
    Stow,
    Echo,
}

impl RequestKind {
    fn id(self) -> &'static str {
        match self {
            RequestKind::Qido => "qido",
            RequestKind::Wado => "wado",
            RequestKind::Stow => "stow",
            RequestKind::Echo => "echo",
        }
    }

    fn label(self) -> &'static str {
        match self {
            RequestKind::Qido => "QIDO-RS",
            RequestKind::Wado => "WADO-RS",
            RequestKind::Stow => "STOW-RS",
            RequestKind::Echo => "Echo",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestOutcome {
    Ok,
    /// No response, an error status, or a broken body.
    Failed,
    /// The body was not read to the end.
    Aborted,
}

impl RequestOutcome {
    fn id(self) -> &'static str {
        match self {
            RequestOutcome::Ok => "ok",
            RequestOutcome::Failed => "failed",
            RequestOutcome::Aborted => "aborted",
        }
    }
}

/// One finished request as the per-kind summary needs it.
#[derive(Clone, Copy, Debug)]
struct RequestSample {
    kind: RequestKind,
    outcome: RequestOutcome,
    retried: bool,
    /// First attempt sent until the headers of the answer used; `UNSET`
    /// without one.
    headers_us: u64,
    /// First attempt sent (or queued, if never sent) until done.
    total_us: u64,
    bytes_in: u64,
    bytes_out: u64,
    download_us: u64,
}

/// One request for the operation's detail view. Times are on the
/// operation's clock.
#[derive(Clone, Debug)]
struct RequestRow {
    kind: RequestKind,
    method: &'static str,
    path: String,
    status: Option<u16>,
    error: Option<String>,
    outcome: RequestOutcome,
    retries: u32,
    queued_us: u64,
    sent_us: Option<u64>,
    uploaded_us: Option<u64>,
    headers_us: Option<u64>,
    done_us: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl RequestRow {
    /// Failed and retried requests rank above every clean one, then by how
    /// long they took from the operation's point of view.
    fn rank(&self) -> (bool, u64) {
        (
            self.outcome != RequestOutcome::Ok || self.retries > 0,
            self.done_us.saturating_sub(self.queued_us),
        )
    }

    fn to_dto(&self) -> BackendRequestDto {
        BackendRequestDto {
            kind: self.kind.id().to_string(),
            label: self.kind.label().to_string(),
            method: self.method.to_string(),
            path: self.path.clone(),
            status: self.status,
            error: self.error.clone(),
            outcome: self.outcome.id().to_string(),
            retries: self.retries,
            queued_us: self.queued_us,
            sent_us: self.sent_us,
            uploaded_us: self.uploaded_us,
            headers_us: self.headers_us,
            done_us: self.done_us,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
        }
    }
}

/// A row in the min-heap of the highest-ranked ones.
struct RankedRow(RequestRow);

impl PartialEq for RankedRow {
    fn eq(&self, other: &Self) -> bool {
        self.0.rank() == other.0.rank()
    }
}

impl Eq for RankedRow {}

impl PartialOrd for RankedRow {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for RankedRow {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.rank().cmp(&other.0.rank())
    }
}

/// The finished requests of one operation in flight.
#[derive(Default)]
struct RequestLog {
    samples: Vec<RequestSample>,
    /// The highest-ranked rows, lowest on top.
    rows: BinaryHeap<Reverse<RankedRow>>,
    rows_dropped: u64,
}

impl RequestLog {
    fn add(&mut self, sample: RequestSample, row: RequestRow) {
        if self.samples.len() < MAX_SAMPLES_PER_OP {
            self.samples.push(sample);
        }
        if self.rows.len() < MAX_ROWS_PER_OP {
            self.rows.push(Reverse(RankedRow(row)));
            return;
        }
        self.rows_dropped += 1;
        let beats_lowest = self.rows.peek().is_some_and(|Reverse(low)| row.rank() > low.0.rank());
        if beats_lowest {
            self.rows.pop();
            self.rows.push(Reverse(RankedRow(row)));
        }
    }
}

/// The rows an operation kept, in the order the requests were queued.
#[derive(Clone, Debug)]
struct RequestRows {
    rows: Vec<RequestRow>,
    rows_dropped: u64,
}

/// A STOW-RS body on its way out — see [`BackendRequest::upload`].
struct UploadState {
    meter: OpMeter,
    /// The upload span while the body is being sent, then the server span
    /// once its last byte has been handed over.
    span: Mutex<Option<Span>>,
    uploaded_at: AtomicU64,
    bytes: AtomicU64,
}

impl UploadState {
    fn sent(&self, n: usize) {
        self.bytes.fetch_add(n as u64, Ordering::Relaxed);
        self.meter.0.bytes_out.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// The last body byte was handed over: the server has the whole request.
    fn ended(&self) {
        let mut span = self.span.lock().unwrap_or_else(PoisonError::into_inner);
        if span.is_some() {
            let _ = self.uploaded_at.compare_exchange(
                UNSET,
                micros(self.meter.elapsed()),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            // The upload span closes as the server span opens.
            *span = Some(self.meter.open_span(Phase::Server));
        }
    }
}

/// The query string as a row shows it: values of parameters outside the
/// frontend request log's allow-list are left out, so a patient's name in a
/// QIDO-RS query shows as the parameter name only.
fn redacted_query(query: &[(String, String)]) -> String {
    query
        .iter()
        .map(|(name, value)| {
            if crate::dicomweb::server::request_log::query_value_shown(name) {
                format!("{name}={value}")
            } else {
                name.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn truncated(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
    s
}

/// Timing of one HTTP request to the DICOMweb backend — one per request, not
/// per attempt — for the operation whose backend call is being awaited.
///
/// Outside such a call ([`Self::current`] found no meter) every method is a
/// no-op, and the request runs as it would untimed.
///
/// Moved along with the response into whatever reads its body. Dropping it
/// files the request, so a reader ending on a stream error, a dropped
/// receiver or a cancelled operation still leaves a row: `aborted` when the
/// body was not read to the end.
#[derive(Default)]
pub struct BackendRequest(Option<Box<Pending>>);

struct Pending {
    meter: OpMeter,
    row: RequestRow,
    download_us: u64,
    complete: bool,
    upload: Option<Arc<UploadState>>,
}

impl BackendRequest {
    /// A request of `kind` about to be made, queued now.
    pub fn current(kind: RequestKind) -> Self {
        let Ok(meter) = BACKEND_METER.try_with(OpMeter::clone) else {
            return Self(None);
        };
        meter.0.relayed.store(true, Ordering::Relaxed);
        meter.0.requests.fetch_add(1, Ordering::Relaxed);
        let queued_us = micros(meter.elapsed());
        Self(Some(Box::new(Pending {
            meter,
            row: RequestRow {
                kind,
                method: "GET",
                path: String::new(),
                status: None,
                error: None,
                outcome: RequestOutcome::Aborted,
                retries: 0,
                queued_us,
                sent_us: None,
                uploaded_us: None,
                headers_us: None,
                done_us: queued_us,
                bytes_in: 0,
                bytes_out: 0,
            },
            download_us: 0,
            complete: false,
            upload: None,
        })))
    }

    /// What is requested: `url` is shown relative to `base_url`, with the
    /// `query` parameters redacted.
    pub fn target(&mut self, method: &'static str, base_url: &str, url: &str, query: &[(String, String)]) {
        let Some(p) = &mut self.0 else { return };
        let path = url.strip_prefix(base_url).unwrap_or(url);
        let mut path = if path.is_empty() { "/".to_string() } else { path.to_string() };
        if !query.is_empty() {
            path.push('?');
            path.push_str(&redacted_query(query));
        }
        p.row.method = method;
        p.row.path = truncated(path, MAX_PATH);
    }

    fn span(&self, phase: Phase) -> Option<Span> {
        self.0.as_ref().map(|p| p.meter.open_span(phase))
    }

    fn now(&self) -> Option<u64> {
        self.0.as_ref().map(|p| micros(p.meter.elapsed()))
    }

    /// Await a connection from the retrieve pool.
    pub async fn pool_wait<F: Future>(&mut self, fut: F) -> F::Output {
        let _span = self.span(Phase::Pool);
        fut.await
    }

    /// Send one attempt, awaiting its response headers.
    pub async fn attempt<F: Future>(&mut self, fut: F) -> F::Output {
        if let (Some(now), Some(p)) = (self.now(), &mut self.0) {
            p.row.sent_us.get_or_insert(now);
        }
        let _span = self.span(Phase::Server);
        fut.await
    }

    /// Back off before retrying.
    pub async fn retry_pause<F: Future>(&mut self, fut: F) -> F::Output {
        if let Some(p) = &mut self.0 {
            p.row.retries += 1;
            p.meter.0.retries.fetch_add(1, Ordering::Relaxed);
        }
        let _span = self.span(Phase::Retry);
        fut.await
    }

    /// Wrap a request body so its bytes are counted and the time until its
    /// last byte is handed over is timed as upload, the time from then until
    /// the headers as server. Send the request with [`Self::uploading`].
    pub fn upload<S, E>(&mut self, body: S) -> impl Stream<Item = Result<Bytes, E>> + Send + 'static
    where
        S: Stream<Item = Result<Bytes, E>> + Send + 'static,
        E: Send + 'static,
    {
        let state = self.0.as_mut().map(|p| {
            let state = Arc::new(UploadState {
                meter: p.meter.clone(),
                span: Mutex::new(None),
                uploaded_at: AtomicU64::new(UNSET),
                bytes: AtomicU64::new(0),
            });
            p.upload = Some(Arc::clone(&state));
            state
        });
        let counted = state.clone();
        body.inspect(move |item| {
            if let (Some(state), Ok(chunk)) = (&counted, item) {
                state.sent(chunk.len());
            }
        })
        .chain(
            futures_util::stream::once(async move {
                if let Some(state) = state {
                    state.ended();
                }
            })
            .filter_map(|()| std::future::ready(None)),
        )
    }

    /// Send a request whose body was wrapped with [`Self::upload`], awaiting
    /// its response headers.
    pub async fn uploading<F: Future>(&mut self, fut: F) -> F::Output {
        let now = self.now();
        let Some(p) = &mut self.0 else { return fut.await };
        p.row.sent_us.get_or_insert(now.unwrap_or_default());
        let state = p.upload.clone();
        if let Some(state) = &state {
            *state.span.lock().unwrap_or_else(PoisonError::into_inner) = Some(p.meter.open_span(Phase::Upload));
        }
        let out = fut.await;
        if let Some(state) = state {
            state.span.lock().unwrap_or_else(PoisonError::into_inner).take();
            let uploaded = state.uploaded_at.load(Ordering::Relaxed);
            p.row.uploaded_us = (uploaded != UNSET).then_some(uploaded);
            p.row.bytes_out = state.bytes.load(Ordering::Relaxed);
        }
        out
    }

    /// Response headers arrived with `status`.
    pub fn responded(&mut self, status: u16) {
        let now = self.now();
        if let Some(p) = &mut self.0 {
            p.row.status = Some(status);
            p.row.headers_us = now;
        }
    }

    /// The request failed: no response, or a broken body. The first reason
    /// given is kept.
    pub fn failed(&mut self, error: impl std::fmt::Display) {
        if let Some(p) = &mut self.0
            && p.row.error.is_none()
        {
            let line = error.to_string().lines().next().unwrap_or_default().to_string();
            p.row.error = Some(truncated(line, MAX_ERROR));
        }
    }

    /// Await response body bytes.
    pub async fn download<F: Future>(&mut self, fut: F) -> F::Output {
        let Some(p) = &mut self.0 else { return fut.await };
        let t = Instant::now();
        let out = {
            let _span = p.meter.open_span(Phase::Download);
            fut.await
        };
        p.download_us += micros(t.elapsed());
        out
    }

    /// `n` response body bytes received.
    pub fn received(&mut self, n: usize) {
        if let Some(p) = &mut self.0 {
            p.row.bytes_in += n as u64;
            p.meter.0.bytes_in.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// Parse what the request returned.
    pub fn decode<T>(&self, f: impl FnOnce() -> T) -> T {
        let _span = self.span(Phase::Decode);
        f()
    }

    /// Everything the caller wanted from the response has been read.
    pub fn complete(&mut self) {
        if let Some(p) = &mut self.0 {
            p.complete = true;
        }
    }
}

impl Drop for BackendRequest {
    fn drop(&mut self) {
        let Some(mut p) = self.0.take() else { return };
        let row = &mut p.row;
        row.done_us = micros(p.meter.elapsed()).max(row.queued_us);
        row.outcome = if row.error.is_some() || row.status.is_some_and(|s| !(200..300).contains(&s)) {
            RequestOutcome::Failed
        } else if p.complete {
            RequestOutcome::Ok
        } else {
            RequestOutcome::Aborted
        };
        let from = row.sent_us.unwrap_or(row.queued_us);
        let sample = RequestSample {
            kind: row.kind,
            outcome: row.outcome,
            retried: row.retries > 0,
            headers_us: row.headers_us.map_or(UNSET, |h| h.saturating_sub(from)),
            total_us: row.done_us.saturating_sub(from),
            bytes_in: row.bytes_in,
            bytes_out: row.bytes_out,
            download_us: p.download_us,
        };
        let meter = p.meter.clone();
        meter.0.request_log.lock().unwrap_or_else(PoisonError::into_inner).add(sample, p.row);
    }
}

/// How a finished operation is filed.
pub struct OpDone {
    pub kind: OpKind,
    pub outcome: Outcome,
    /// Final DIMSE or HTTP status, where there is one.
    pub status: Option<u16>,
    /// Backend that served it: `archive`, `dicomweb` or `dimse`.
    pub via: &'static str,
    /// AE title or address of the requester (for SEND-RS, the destination).
    pub peer: String,
    pub assoc_id: Option<u64>,
}

// ── Records ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct OpRecord {
    seq: u64,
    kind: OpKind,
    via: &'static str,
    peer: String,
    assoc_id: Option<u64>,
    started: SystemTime,
    total_us: u64,
    receive_us: u64,
    backend_us: u64,
    delivery_us: u64,
    first_us: Option<u64>,
    instances: u64,
    bytes: u64,
    outcome: Outcome,
    status: Option<u16>,
    details: Details,
    /// `[database, files, thread wait, pickup]` in microseconds, when the
    /// archive timed them.
    archive: Option<[u64; 4]>,
    /// When the DICOMweb backend timed requests for it.
    dicomweb: Option<DicomWebTiming>,
    /// Its backend request rows, until evicted.
    requests: Option<Box<RequestRows>>,
    rows_evicted: bool,
}

/// The DICOMweb backend's phases and counters for one operation.
#[derive(Clone, Copy, Debug, Default)]
struct DicomWebTiming {
    /// In [`Self::PHASES`] order, then pickup.
    phases_us: [u64; 7],
    requests: u64,
    retries: u64,
    bytes_in: u64,
    bytes_out: u64,
}

impl DicomWebTiming {
    const PHASES: [Phase; 6] =
        [Phase::Pool, Phase::Server, Phase::Upload, Phase::Download, Phase::Decode, Phase::Retry];

    fn of(meter: &OpMeter) -> Self {
        let m = &meter.0;
        let mut phases_us = [0; 7];
        for (us, phase) in phases_us.iter_mut().zip(Self::PHASES) {
            *us = meter.phase_total(phase);
        }
        phases_us[6] = m.resume_us.load(Ordering::Relaxed);
        Self {
            phases_us,
            requests: m.requests.load(Ordering::Relaxed),
            retries: m.retries.load(Ordering::Relaxed),
            bytes_in: m.bytes_in.load(Ordering::Relaxed),
            bytes_out: m.bytes_out.load(Ordering::Relaxed),
        }
    }

    fn to_dto(self) -> DicomWebPhasesDto {
        let [pool_us, server_us, upload_us, download_us, decode_us, retry_us, resume_us] = self.phases_us;
        DicomWebPhasesDto {
            pool_us,
            server_us,
            upload_us,
            download_us,
            decode_us,
            retry_us,
            resume_us,
            requests: self.requests,
            retries: self.retries,
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
        }
    }
}

impl OpRecord {
    /// Whatever is not receiving, backend or delivery: decoding, transcoding,
    /// encoding, scheduling.
    fn gateway_us(&self) -> u64 {
        self.total_us
            .saturating_sub(self.receive_us)
            .saturating_sub(self.backend_us)
            .saturating_sub(self.delivery_us)
    }

    fn to_dto(&self) -> OpRecordDto {
        OpRecordDto {
            seq: self.seq,
            kind: self.kind.id().to_string(),
            label: self.kind.label().to_string(),
            protocol: self.kind.protocol().to_string(),
            via: self.via.to_string(),
            peer: self.peer.clone(),
            assoc_id: self.assoc_id,
            unix_ms: unix_ms(self.started),
            total_us: self.total_us,
            receive_us: self.receive_us,
            backend_us: self.backend_us,
            delivery_us: self.delivery_us,
            gateway_us: self.gateway_us(),
            first_us: self.first_us,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome.id().to_string(),
            status: self.status,
            archive: self.archive.map(|[db_us, file_us, queue_us, resume_us]| ArchivePhasesDto {
                db_us,
                file_us,
                queue_us,
                resume_us,
            }),
            dicomweb: self.dicomweb.map(DicomWebTiming::to_dto),
            request_rows: self.requests.as_ref().map_or(0, |r| r.rows.len() as u32),
            rows_evicted: self.rows_evicted,
            study_uid: self.details.study_uid.clone(),
            series_uid: self.details.series_uid.clone(),
            sop_instance_uid: self.details.requested_instance.clone().or_else(|| {
                (self.instances == 1).then(|| self.details.first_instance.clone()).flatten()
            }),
            sop_classes: self
                .details
                .sop_classes
                .iter()
                .map(|(uid, count)| SopClassCountDto {
                    uid: uid.clone(),
                    name: sop_class_name(uid),
                    count: *count,
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct AssocRecord {
    seq: u64,
    assoc_id: u64,
    /// Opened by the gateway — a C-STORE sub-operation association — rather
    /// than accepted from a peer.
    outbound: bool,
    peer_aet: String,
    peer_addr: String,
    started: SystemTime,
    total_us: u64,
    setup_us: Option<u64>,
    ops: u32,
    instances: u64,
    bytes: u64,
    outcome: AssocOutcome,
}

impl AssocRecord {
    fn to_dto(&self) -> AssocRecordDto {
        AssocRecordDto {
            seq: self.seq,
            assoc_id: self.assoc_id,
            direction: if self.outbound { "out" } else { "in" }.to_string(),
            peer_aet: self.peer_aet.clone(),
            peer_addr: self.peer_addr.clone(),
            unix_ms: unix_ms(self.started),
            total_us: self.total_us,
            setup_us: self.setup_us,
            ops: self.ops,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome.id().to_string(),
        }
    }
}

// ── Association meter ─────────────────────────────────────────────────────────

/// Timing for one DIMSE association, recorded when it is dropped.
///
/// Dropping is what records it, so every way out of the connection handler —
/// an early return, a `?`, a panic unwinding — still leaves a row.
///
/// Inbound associations carry operations, each filed with [`Self::record`].
/// Outbound ones — the C-STORE associations a C-MOVE or SEND-RS opens to its
/// destination — count their C-STOREs with [`Self::stored`]; those are part of
/// the operation that opened them, not operations of their own.
pub struct AssocMeter {
    perf: Arc<PerfRecorder>,
    id: u64,
    outbound: bool,
    via: &'static str,
    started: Instant,
    started_wall: SystemTime,
    peer_addr: String,
    peer_aet: String,
    setup: Option<Duration>,
    ops: u32,
    instances: u64,
    bytes: u64,
    outcome: AssocOutcome,
}

impl AssocMeter {
    pub fn start(perf: Arc<PerfRecorder>, id: u64, peer_addr: String, via: &'static str) -> Self {
        Self {
            perf,
            id,
            outbound: false,
            via,
            started: Instant::now(),
            started_wall: SystemTime::now(),
            peer_addr,
            peer_aet: String::new(),
            setup: None,
            ops: 0,
            instances: 0,
            bytes: 0,
            outcome: AssocOutcome::NegotiationFailed,
        }
    }

    /// An association the gateway is about to request from `peer_aet` at
    /// `peer_addr`; its setup runs until A-ASSOCIATE-AC is received.
    pub fn outbound(perf: Arc<PerfRecorder>, id: u64, peer_addr: String, peer_aet: &str) -> Self {
        let mut meter = Self::start(perf, id, peer_addr, "dimse");
        meter.outbound = true;
        meter.peer_aet = peer_aet.to_string();
        meter
    }

    /// A-ASSOCIATE-AC sent (inbound) or received (outbound). Until a clean end
    /// is reported the association counts as aborted.
    pub fn established(&mut self, peer_aet: &str) {
        self.setup = Some(self.started.elapsed());
        self.peer_aet = peer_aet.to_string();
        self.outcome = AssocOutcome::Aborted;
    }

    pub fn set_outcome(&mut self, outcome: AssocOutcome) {
        self.outcome = outcome;
    }

    /// One C-STORE answered on an outbound association, with the bytes sent
    /// when the destination stored the instance.
    pub fn stored(&mut self, bytes: Option<u64>) {
        self.ops = self.ops.saturating_add(1);
        if let Some(bytes) = bytes {
            self.instances += 1;
            self.bytes += bytes;
        }
    }

    /// File one finished operation on this association.
    pub fn record(&mut self, meter: &OpMeter, kind: OpKind, status: u16) {
        self.ops = self.ops.saturating_add(1);
        self.instances += meter.instance_count();
        self.bytes += meter.byte_count();
        self.perf.record_op(
            meter,
            OpDone {
                kind,
                outcome: Outcome::from_dimse_status(status),
                status: Some(status),
                via: self.via,
                peer: self.peer_aet.clone(),
                assoc_id: Some(self.id),
            },
        );
    }
}

impl Drop for AssocMeter {
    fn drop(&mut self) {
        self.perf.record_assoc(AssocRecord {
            seq: 0,
            assoc_id: self.id,
            outbound: self.outbound,
            peer_aet: std::mem::take(&mut self.peer_aet),
            peer_addr: std::mem::take(&mut self.peer_addr),
            started: self.started_wall,
            total_us: micros(self.started.elapsed()),
            setup_us: self.setup.map(micros),
            ops: self.ops,
            instances: self.instances,
            bytes: self.bytes,
            outcome: self.outcome,
        });
    }
}

// ── Histogram ─────────────────────────────────────────────────────────────────

/// Buckets per doubling of the duration: each bucket is ≈ 9 % wide.
const SUB_BUCKETS: f64 = 8.0;
/// 40 octaves of microseconds: up to ≈ 12 days.
const BUCKETS: usize = 320;

/// Log-spaced latency histogram in microseconds, allocated on first use.
#[derive(Clone, Default)]
struct Histogram {
    counts: Vec<u32>,
    n: u64,
}

impl Histogram {
    fn index(us: u64) -> usize {
        if us <= 1 {
            return 0;
        }
        (((us as f64).log2() * SUB_BUCKETS) as usize).min(BUCKETS - 1)
    }

    fn upper(i: usize) -> u64 {
        2f64.powf((i as f64 + 1.0) / SUB_BUCKETS).ceil() as u64
    }

    fn add(&mut self, us: u64) {
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        let i = Self::index(us);
        self.counts[i] = self.counts[i].saturating_add(1);
        self.n += 1;
    }

    fn merge(&mut self, other: &Histogram) {
        if other.n == 0 {
            return;
        }
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine = mine.saturating_add(*theirs);
        }
        self.n += other.n;
    }

    /// The upper bound of the bucket holding quantile `q`, clamped to the
    /// exact maximum — so "p95 = X" reads "95 % finished within X".
    fn quantile(&self, q: f64, max_us: u64) -> Option<u64> {
        if self.n == 0 {
            return None;
        }
        let rank = ((q * self.n as f64).ceil() as u64).clamp(1, self.n);
        let mut seen = 0u64;
        for (i, count) in self.counts.iter().enumerate() {
            seen += u64::from(*count);
            if seen >= rank {
                return Some(Self::upper(i).min(max_us));
            }
        }
        Some(max_us)
    }
}

// ── Aggregates ────────────────────────────────────────────────────────────────

trait Merge {
    fn merge(&mut self, other: &Self);
}

fn mean(sum: u64, n: u64) -> Option<u64> {
    (n > 0).then(|| sum / n)
}

/// Per-kind aggregate. Latency figures cover completed operations only
/// (success and warning); failures and aborts are counted, never averaged in.
#[derive(Clone, Default)]
struct OpStats {
    ok: u64,
    warnings: u64,
    failed: u64,
    aborted: u64,
    hist: Histogram,
    max_us: u64,
    sum_us: u64,
    sum_receive_us: u64,
    sum_backend_us: u64,
    sum_delivery_us: u64,
    sum_gateway_us: u64,
    sum_first_us: u64,
    first_n: u64,
    instances: u64,
    bytes: u64,
    sum_db_us: u64,
    sum_file_us: u64,
    sum_queue_us: u64,
    sum_resume_us: u64,
    /// Completed operations the archive timed.
    phased_n: u64,
    /// Summed DICOMweb phases, in [`DicomWebTiming`] order, and requests.
    sum_dicomweb_us: [u64; 7],
    sum_requests: u64,
    /// Completed operations the DICOMweb backend timed.
    relayed_n: u64,
}

impl OpStats {
    fn add(&mut self, r: &OpRecord) {
        match r.outcome {
            Outcome::Success => self.ok += 1,
            Outcome::Warning => self.warnings += 1,
            Outcome::Failure => self.failed += 1,
            Outcome::Aborted => self.aborted += 1,
        }
        if !r.outcome.completed() {
            return;
        }
        self.hist.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
        self.sum_us += r.total_us;
        self.sum_receive_us += r.receive_us;
        self.sum_backend_us += r.backend_us;
        self.sum_delivery_us += r.delivery_us;
        self.sum_gateway_us += r.gateway_us();
        if let Some(first) = r.first_us {
            self.sum_first_us += first;
            self.first_n += 1;
        }
        self.instances += r.instances;
        self.bytes += r.bytes;
        if let Some([db, file, queue, resume]) = r.archive {
            self.sum_db_us += db;
            self.sum_file_us += file;
            self.sum_queue_us += queue;
            self.sum_resume_us += resume;
            self.phased_n += 1;
        }
        if let Some(dw) = &r.dicomweb {
            for (sum, us) in self.sum_dicomweb_us.iter_mut().zip(dw.phases_us) {
                *sum += us;
            }
            self.sum_requests += dw.requests;
            self.relayed_n += 1;
        }
    }

    fn to_dto(&self) -> OpStatsDto {
        let n = self.hist.n;
        OpStatsDto {
            ok: self.ok,
            warnings: self.warnings,
            failed: self.failed,
            aborted: self.aborted,
            p50_us: self.hist.quantile(0.50, self.max_us),
            p95_us: self.hist.quantile(0.95, self.max_us),
            p99_us: self.hist.quantile(0.99, self.max_us),
            max_us: (n > 0).then_some(self.max_us),
            mean_us: mean(self.sum_us, n),
            mean_receive_us: mean(self.sum_receive_us, n),
            mean_backend_us: mean(self.sum_backend_us, n),
            mean_delivery_us: mean(self.sum_delivery_us, n),
            mean_gateway_us: mean(self.sum_gateway_us, n),
            mean_first_us: mean(self.sum_first_us, self.first_n),
            mean_db_us: mean(self.sum_db_us, self.phased_n),
            mean_file_us: mean(self.sum_file_us, self.phased_n),
            mean_queue_us: mean(self.sum_queue_us, self.phased_n),
            mean_resume_us: mean(self.sum_resume_us, self.phased_n),
            dicomweb: (self.relayed_n > 0).then(|| {
                let [pool_us, server_us, upload_us, download_us, decode_us, retry_us, resume_us] =
                    self.sum_dicomweb_us.map(|sum| sum / self.relayed_n);
                DicomWebMeansDto {
                    pool_us,
                    server_us,
                    upload_us,
                    download_us,
                    decode_us,
                    retry_us,
                    resume_us,
                    requests: self.sum_requests as f64 / self.relayed_n as f64,
                }
            }),
            instances: self.instances,
            bytes: self.bytes,
            busy_us: self.sum_us,
        }
    }
}

impl Merge for OpStats {
    fn merge(&mut self, o: &Self) {
        self.ok += o.ok;
        self.warnings += o.warnings;
        self.failed += o.failed;
        self.aborted += o.aborted;
        self.hist.merge(&o.hist);
        self.max_us = self.max_us.max(o.max_us);
        self.sum_us += o.sum_us;
        self.sum_receive_us += o.sum_receive_us;
        self.sum_backend_us += o.sum_backend_us;
        self.sum_delivery_us += o.sum_delivery_us;
        self.sum_gateway_us += o.sum_gateway_us;
        self.sum_first_us += o.sum_first_us;
        self.first_n += o.first_n;
        self.sum_db_us += o.sum_db_us;
        self.sum_file_us += o.sum_file_us;
        self.sum_queue_us += o.sum_queue_us;
        self.sum_resume_us += o.sum_resume_us;
        self.phased_n += o.phased_n;
        for (sum, theirs) in self.sum_dicomweb_us.iter_mut().zip(o.sum_dicomweb_us) {
            *sum += theirs;
        }
        self.sum_requests += o.sum_requests;
        self.relayed_n += o.relayed_n;
        self.instances += o.instances;
        self.bytes += o.bytes;
    }
}

/// Association aggregate. Durations cover associations that were established
/// and ended by the peer or the idle timer; refusals and failed negotiations
/// are counted only.
#[derive(Clone, Default)]
struct AssocStats {
    released: u64,
    idle_timeout: u64,
    aborted: u64,
    failed: u64,
    hist: Histogram,
    max_us: u64,
    sum_us: u64,
    sum_setup_us: u64,
    ops: u64,
    instances: u64,
    bytes: u64,
}

impl AssocStats {
    fn add(&mut self, r: &AssocRecord) {
        match r.outcome {
            AssocOutcome::Released => self.released += 1,
            AssocOutcome::IdleTimeout => self.idle_timeout += 1,
            AssocOutcome::PeerAborted | AssocOutcome::Aborted => self.aborted += 1,
            AssocOutcome::Refused
            | AssocOutcome::LimitReached
            | AssocOutcome::NegotiationFailed
            | AssocOutcome::PeerBusy => {
                self.failed += 1;
                return;
            }
        }
        self.hist.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
        self.sum_us += r.total_us;
        self.sum_setup_us += r.setup_us.unwrap_or(0);
        self.ops += u64::from(r.ops);
        self.instances += r.instances;
        self.bytes += r.bytes;
    }

    fn to_dto(&self) -> AssocStatsDto {
        let n = self.hist.n;
        AssocStatsDto {
            released: self.released,
            idle_timeout: self.idle_timeout,
            aborted: self.aborted,
            failed: self.failed,
            p50_us: self.hist.quantile(0.50, self.max_us),
            p95_us: self.hist.quantile(0.95, self.max_us),
            max_us: (n > 0).then_some(self.max_us),
            mean_us: mean(self.sum_us, n),
            mean_setup_us: mean(self.sum_setup_us, n),
            mean_ops: (n > 0).then(|| self.ops as f64 / n as f64),
            instances: self.instances,
            bytes: self.bytes,
        }
    }
}

impl Merge for AssocStats {
    fn merge(&mut self, o: &Self) {
        self.released += o.released;
        self.idle_timeout += o.idle_timeout;
        self.aborted += o.aborted;
        self.failed += o.failed;
        self.hist.merge(&o.hist);
        self.max_us = self.max_us.max(o.max_us);
        self.sum_us += o.sum_us;
        self.sum_setup_us += o.sum_setup_us;
        self.ops += o.ops;
        self.instances += o.instances;
        self.bytes += o.bytes;
    }
}

/// Per request kind of the DICOMweb backend. Durations cover requests that
/// were answered and read to the end — whatever their status — measured from
/// the first attempt, so a parallel download's wait for a connection is the
/// gateway's, not the backend's, and stays out.
#[derive(Clone, Default)]
struct RequestStats {
    count: u64,
    failed: u64,
    aborted: u64,
    retried: u64,
    headers: Histogram,
    total: Histogram,
    max_headers_us: u64,
    max_us: u64,
    bytes_in: u64,
    bytes_out: u64,
    download_us: u64,
}

impl RequestStats {
    fn add(&mut self, r: &RequestSample) {
        self.count += 1;
        match r.outcome {
            RequestOutcome::Ok => {}
            RequestOutcome::Failed => self.failed += 1,
            RequestOutcome::Aborted => self.aborted += 1,
        }
        if r.retried {
            self.retried += 1;
        }
        self.bytes_in += r.bytes_in;
        self.bytes_out += r.bytes_out;
        self.download_us += r.download_us;
        if r.headers_us == UNSET || r.outcome == RequestOutcome::Aborted {
            return;
        }
        self.headers.add(r.headers_us);
        self.max_headers_us = self.max_headers_us.max(r.headers_us);
        self.total.add(r.total_us);
        self.max_us = self.max_us.max(r.total_us);
    }

    fn to_dto(&self) -> RequestStatsDto {
        RequestStatsDto {
            count: self.count,
            failed: self.failed,
            aborted: self.aborted,
            retried: self.retried,
            p50_headers_us: self.headers.quantile(0.50, self.max_headers_us),
            p95_headers_us: self.headers.quantile(0.95, self.max_headers_us),
            p50_us: self.total.quantile(0.50, self.max_us),
            p95_us: self.total.quantile(0.95, self.max_us),
            max_us: (self.total.n > 0).then_some(self.max_us),
            bytes_in: self.bytes_in,
            bytes_out: self.bytes_out,
            download_us: self.download_us,
        }
    }
}

impl Merge for RequestStats {
    fn merge(&mut self, o: &Self) {
        self.count += o.count;
        self.failed += o.failed;
        self.aborted += o.aborted;
        self.retried += o.retried;
        self.headers.merge(&o.headers);
        self.total.merge(&o.total);
        self.max_headers_us = self.max_headers_us.max(o.max_headers_us);
        self.max_us = self.max_us.max(o.max_us);
        self.bytes_in += o.bytes_in;
        self.bytes_out += o.bytes_out;
        self.download_us += o.download_us;
    }
}

/// A cumulative aggregate plus one-minute slots for the recent window.
#[derive(Default)]
struct Windowed<T> {
    total: T,
    slots: VecDeque<(u64, T)>,
}

impl<T: Default + Merge> Windowed<T> {
    fn record(&mut self, minute: u64, add: impl Fn(&mut T)) {
        add(&mut self.total);
        self.expire(minute);
        if self.slots.back().is_none_or(|(m, _)| *m != minute) {
            self.slots.push_back((minute, T::default()));
        }
        if let Some((_, slot)) = self.slots.back_mut() {
            add(slot);
        }
    }

    fn expire(&mut self, minute: u64) {
        while self.slots.front().is_some_and(|(m, _)| m + WINDOW_MINUTES <= minute) {
            self.slots.pop_front();
        }
    }

    fn recent(&self, minute: u64) -> T {
        let mut out = T::default();
        for (_, slot) in self.slots.iter().filter(|(m, _)| m + WINDOW_MINUTES > minute) {
            out.merge(slot);
        }
        out
    }
}

// ── Recorder ──────────────────────────────────────────────────────────────────

struct KindEntry {
    via: &'static str,
    stats: Windowed<OpStats>,
}

struct Inner {
    /// Bumped by [`PerfRecorder::reset`], so a page holding rows from before
    /// knows to drop them rather than mixing two runs.
    generation: u64,
    since: SystemTime,
    next_op_seq: u64,
    next_assoc_seq: u64,
    ops: VecDeque<OpRecord>,
    assocs: VecDeque<AssocRecord>,
    kinds: HashMap<OpKind, KindEntry>,
    assoc_stats: Windowed<AssocStats>,
    /// Kept apart: the gateway's own C-STORE associations say nothing about
    /// how its peers use it.
    out_assoc_stats: Windowed<AssocStats>,
    request_stats: HashMap<RequestKind, Windowed<RequestStats>>,
    /// Request rows held by the records in `ops` — see [`MAX_HELD_ROWS`].
    held_rows: usize,
}

impl Inner {
    fn new(generation: u64) -> Self {
        Self {
            generation,
            since: SystemTime::now(),
            next_op_seq: 1,
            next_assoc_seq: 1,
            ops: VecDeque::with_capacity(MAX_OPS),
            assocs: VecDeque::new(),
            kinds: HashMap::new(),
            assoc_stats: Windowed::default(),
            out_assoc_stats: Windowed::default(),
            request_stats: HashMap::new(),
            held_rows: 0,
        }
    }

    /// Take rows from the oldest operations until at most `MAX_HELD_ROWS`
    /// are held. Their phases and counters stay.
    fn evict_rows(&mut self) {
        let mut ops = self.ops.iter_mut();
        while self.held_rows > MAX_HELD_ROWS {
            let Some(op) = ops.next() else { break };
            if let Some(rows) = op.requests.take() {
                self.held_rows -= rows.rows.len();
                op.rows_evicted = true;
            }
        }
    }
}

fn held(record: &OpRecord) -> usize {
    record.requests.as_ref().map_or(0, |r| r.rows.len())
}

/// In-memory store of finished measurements. One short lock per finished
/// operation or association; nothing on the path of work still in flight.
pub struct PerfRecorder {
    epoch: Instant,
    /// Per [`OpKind::index`]: whether that kind is recorded at all. Atomics,
    /// because the HTTP layer asks before every request.
    recorded: [AtomicBool; OpKind::ALL.len()],
    /// Per [`OpKind::index`]: switched off by `[performance] exclude`.
    excluded_in_config: [AtomicBool; OpKind::ALL.len()],
    inner: Mutex<Inner>,
}

impl Default for PerfRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfRecorder {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            recorded: std::array::from_fn(|_| AtomicBool::new(true)),
            excluded_in_config: std::array::from_fn(|_| AtomicBool::new(false)),
            inner: Mutex::new(Inner::new(0)),
        }
    }

    /// Apply `[performance] exclude` at startup. Returns the entries that name
    /// no operation kind, for the caller to warn about.
    pub fn configure(&self, exclude: &[String]) -> Vec<String> {
        let mut unknown = Vec::new();
        for id in exclude {
            match OpKind::from_id(id.trim()) {
                Some(kind) => {
                    self.recorded[kind.index()].store(false, Ordering::Relaxed);
                    self.excluded_in_config[kind.index()].store(true, Ordering::Relaxed);
                }
                None => unknown.push(id.clone()),
            }
        }
        unknown
    }

    pub fn is_recorded(&self, kind: OpKind) -> bool {
        self.recorded[kind.index()].load(Ordering::Relaxed)
    }

    /// Switch recording of one kind until the next restart. Measurements
    /// already taken are kept.
    pub fn set_recorded(&self, kind: OpKind, recorded: bool) {
        self.recorded[kind.index()].store(recorded, Ordering::Relaxed);
    }

    fn minute(&self) -> u64 {
        self.epoch.elapsed().as_secs() / 60
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Close `meter` now and file it.
    pub fn record_op(&self, meter: &OpMeter, done: OpDone) {
        if !self.is_recorded(done.kind) {
            return;
        }
        let m = &meter.0;
        let first_us = m.first_us.load(Ordering::Relaxed);
        let log = std::mem::take(&mut *m.request_log.lock().unwrap_or_else(PoisonError::into_inner));
        let requests = (!log.rows.is_empty()).then(|| {
            let mut rows: Vec<RequestRow> = log.rows.into_iter().map(|Reverse(RankedRow(row))| row).collect();
            rows.sort_by_key(|row| row.queued_us);
            Box::new(RequestRows { rows, rows_dropped: log.rows_dropped })
        });
        let record = OpRecord {
            seq: 0,
            kind: done.kind,
            via: done.via,
            peer: done.peer,
            assoc_id: done.assoc_id,
            started: m.started_wall,
            total_us: micros(meter.elapsed()),
            receive_us: m.receive_us.load(Ordering::Relaxed),
            backend_us: m.backend_us.load(Ordering::Relaxed),
            delivery_us: m.delivery_us.load(Ordering::Relaxed),
            first_us: (first_us != UNSET).then_some(first_us),
            instances: m.instances.load(Ordering::Relaxed),
            bytes: m.bytes.load(Ordering::Relaxed),
            outcome: if m.failed.load(Ordering::Relaxed) && done.outcome.completed() {
                Outcome::Failure
            } else {
                done.outcome
            },
            status: done.status,
            details: std::mem::take(&mut *meter.details()),
            archive: m.phased.load(Ordering::Relaxed).then(|| {
                [
                    meter.phase_total(Phase::Db),
                    meter.phase_total(Phase::File),
                    meter.phase_total(Phase::Queue),
                    m.resume_us.load(Ordering::Relaxed),
                ]
            }),
            dicomweb: m.relayed.load(Ordering::Relaxed).then(|| DicomWebTiming::of(meter)),
            requests,
            rows_evicted: false,
        };
        self.push_op(record, &log.samples);
    }

    fn push_op(&self, mut record: OpRecord, samples: &[RequestSample]) {
        let minute = self.minute();
        let mut inner = self.lock();
        record.seq = inner.next_op_seq;
        inner.next_op_seq += 1;

        let entry = inner.kinds.entry(record.kind).or_insert_with(|| KindEntry {
            via: record.via,
            stats: Windowed::default(),
        });
        entry.via = record.via;
        entry.stats.record(minute, |s| s.add(&record));

        for sample in samples {
            inner
                .request_stats
                .entry(sample.kind)
                .or_default()
                .record(minute, |s| s.add(sample));
        }

        if inner.ops.len() >= MAX_OPS
            && let Some(old) = inner.ops.pop_front()
        {
            inner.held_rows -= held(&old);
        }
        inner.held_rows += held(&record);
        inner.ops.push_back(record);
        inner.evict_rows();
    }

    /// The backend request rows of operation `seq`, while it is held and the
    /// measurements have not been reset since `generation`.
    pub fn op_requests(&self, seq: u64, generation: u64) -> Option<OpRequestsDto> {
        let inner = self.lock();
        if generation != inner.generation {
            return None;
        }
        let op = inner.ops.iter().find(|r| r.seq == seq)?;
        Some(OpRequestsDto {
            requests: op.dicomweb.map_or(0, |dw| dw.requests),
            rows_dropped: op.requests.as_ref().map_or(0, |r| r.rows_dropped),
            rows_evicted: op.rows_evicted,
            rows: op
                .requests
                .as_ref()
                .map(|r| r.rows.iter().map(RequestRow::to_dto).collect())
                .unwrap_or_default(),
        })
    }

    fn record_assoc(&self, mut record: AssocRecord) {
        let minute = self.minute();
        let mut inner = self.lock();
        record.seq = inner.next_assoc_seq;
        inner.next_assoc_seq += 1;
        let stats = if record.outbound { &mut inner.out_assoc_stats } else { &mut inner.assoc_stats };
        stats.record(minute, |s| s.add(&record));
        if inner.assocs.len() >= MAX_ASSOCS {
            inner.assocs.pop_front();
        }
        inner.assocs.push_back(record);
    }

    /// Forget everything measured so far.
    pub fn reset(&self) {
        let mut inner = self.lock();
        let generation = inner.generation + 1;
        *inner = Inner::new(generation);
    }

    /// Records newer than the cursors plus the current aggregates.
    ///
    /// Cursors from another generation are ignored: the client is holding rows
    /// from before a reset and gets the whole current set instead.
    pub fn report(&self, since_op_seq: u64, since_assoc_seq: u64, generation: u64) -> PerfReportDto {
        let minute = self.minute();
        let inner = self.lock();
        let (since_op_seq, since_assoc_seq) = if generation == inner.generation {
            (since_op_seq, since_assoc_seq)
        } else {
            (0, 0)
        };

        let mut kinds: Vec<(&OpKind, &KindEntry)> = inner.kinds.iter().collect();
        kinds.sort_by_key(|(kind, _)| **kind);

        PerfReportDto {
            generation: inner.generation,
            since_unix_ms: unix_ms(inner.since),
            now_unix_ms: unix_ms(SystemTime::now()),
            window_secs: WINDOW_MINUTES * 60,
            op_seq: inner.next_op_seq - 1,
            assoc_seq: inner.next_assoc_seq - 1,
            ops: inner.ops.iter().filter(|r| r.seq > since_op_seq).map(OpRecord::to_dto).collect(),
            assocs: inner
                .assocs
                .iter()
                .filter(|r| r.seq > since_assoc_seq)
                .map(AssocRecord::to_dto)
                .collect(),
            op_summary: kinds
                .into_iter()
                .map(|(kind, entry)| OpSummaryDto {
                    kind: kind.id().to_string(),
                    label: kind.label().to_string(),
                    protocol: kind.protocol().to_string(),
                    via: entry.via.to_string(),
                    recent: entry.stats.recent(minute).to_dto(),
                    total: entry.stats.total.to_dto(),
                })
                .collect(),
            assoc_summary: AssocSummaryDto {
                recent: inner.assoc_stats.recent(minute).to_dto(),
                total: inner.assoc_stats.total.to_dto(),
            },
            out_assoc_summary: AssocSummaryDto {
                recent: inner.out_assoc_stats.recent(minute).to_dto(),
                total: inner.out_assoc_stats.total.to_dto(),
            },
            request_summary: {
                let mut kinds: Vec<_> = inner.request_stats.iter().collect();
                kinds.sort_by_key(|(kind, _)| **kind);
                kinds
                    .into_iter()
                    .map(|(kind, stats)| RequestSummaryDto {
                        kind: kind.id().to_string(),
                        label: kind.label().to_string(),
                        recent: stats.recent(minute).to_dto(),
                        total: stats.total.to_dto(),
                    })
                    .collect()
            },
            kinds: OpKind::ALL
                .into_iter()
                .map(|kind| PerfKindDto {
                    kind: kind.id().to_string(),
                    label: kind.label().to_string(),
                    protocol: kind.protocol().to_string(),
                    recorded: self.is_recorded(kind),
                    excluded_in_config: self.excluded_in_config[kind.index()].load(Ordering::Relaxed),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    /// A read of a file-backed instance made while it is being sent counts as
    /// file work and backend time, and is left out of the delivery around it.
    #[tokio::test]
    async fn streamed_reads_count_as_backend_and_file_not_delivery() {
        use std::sync::atomic::Ordering::Relaxed;
        use std::time::Duration;

        let meter = super::OpMeter::start();
        let phases = meter.backend(async { super::ArchivePhases::current() }).await;
        let backend_before = meter.0.backend_us.load(Relaxed);
        meter.delivery(|| {
            phases.streamed_read(|| std::thread::sleep(Duration::from_millis(30)));
            std::thread::sleep(Duration::from_millis(10));
        });
        let file = meter.phase_total(super::Phase::File);
        let backend = meter.0.backend_us.load(Relaxed) - backend_before;
        let delivery = meter.0.delivery_us.load(Relaxed);
        assert!(file >= 30_000 && backend >= 30_000, "file {file} µs, backend {backend} µs");
        assert!((10_000..25_000).contains(&delivery), "delivery {delivery} µs must leave the read out");
    }

    /// File work running several at once counts the wall time it covers, not
    /// the sum of its durations — or parallel reads would outgrow the backend
    /// wait they are part of. Work one after the other still adds up.
    #[tokio::test]
    async fn overlapping_file_work_counts_the_wall_time_it_covers() {
        use std::time::Duration;

        let meter = super::OpMeter::start();
        let phases = meter.backend(async { super::ArchivePhases::current() }).await;
        std::thread::scope(|s| {
            for _ in 0..4 {
                let phases = phases.clone();
                s.spawn(move || phases.file(|| std::thread::sleep(Duration::from_millis(40))));
            }
        });
        let overlapped = meter.phase_total(super::Phase::File);
        assert!(
            (40_000..120_000).contains(&overlapped),
            "four overlapping 40 ms reads cover ~40 ms, not 160: {overlapped} µs"
        );

        phases.file(|| std::thread::sleep(Duration::from_millis(40)));
        phases.file(|| std::thread::sleep(Duration::from_millis(40)));
        let sequential = meter.phase_total(super::Phase::File) - overlapped;
        assert!(sequential >= 80_000, "reads one after the other add up: {sequential} µs");
    }

    /// C-STOREs sent over parallel associations count the wall time they
    /// cover, or a parallel C-MOVE would report more delivery than it took.
    /// Deliveries one after the other still add up.
    #[test]
    fn overlapping_deliveries_count_the_wall_time_they_cover() {
        use std::sync::atomic::Ordering::Relaxed;
        use std::time::Duration;

        let meter = super::OpMeter::start();
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| meter.delivery(|| std::thread::sleep(Duration::from_millis(60))));
            }
        });
        let overlapped = meter.0.delivery_us.load(Relaxed);
        assert!(
            (60_000..110_000).contains(&overlapped),
            "two overlapping 60 ms deliveries cover ~60 ms, not 120: {overlapped} µs"
        );

        meter.delivery(|| std::thread::sleep(Duration::from_millis(30)));
        meter.delivery(|| std::thread::sleep(Duration::from_millis(30)));
        let sequential = meter.0.delivery_us.load(Relaxed) - overlapped;
        assert!(sequential >= 60_000, "deliveries one after the other add up: {sequential} µs");
    }

    use super::*;

    fn done(kind: OpKind, outcome: Outcome) -> OpDone {
        OpDone { kind, outcome, status: None, via: "test", peer: "PEER".into(), assoc_id: None }
    }

    #[test]
    fn histogram_quantiles_are_within_one_bucket() {
        let mut h = Histogram::default();
        for ms in 1..=100u64 {
            h.add(ms * 1000);
        }
        let p50 = h.quantile(0.5, 100_000).unwrap();
        assert!((50_000..=55_000).contains(&p50), "p50 = {p50}");
        let p99 = h.quantile(0.99, 100_000).unwrap();
        assert!((99_000..=100_000).contains(&p99), "p99 = {p99}");
        assert_eq!(h.quantile(1.0, 100_000), Some(100_000), "clamped to the exact maximum");
        assert_eq!(Histogram::default().quantile(0.5, 0), None);
    }

    #[test]
    fn histogram_handles_extremes() {
        let mut h = Histogram::default();
        h.add(0);
        h.add(u64::MAX - 1);
        assert_eq!(h.n, 2);
        assert_eq!(h.quantile(0.5, u64::MAX - 1), Some(2));
    }

    #[test]
    fn window_drops_slots_older_than_five_minutes() {
        #[derive(Default, Clone)]
        struct Count(u64);
        impl Merge for Count {
            fn merge(&mut self, o: &Self) { self.0 += o.0; }
        }

        let mut w: Windowed<Count> = Windowed::default();
        w.record(0, |c| c.0 += 1);
        w.record(3, |c| c.0 += 10);
        assert_eq!(w.recent(4).0, 11);
        assert_eq!(w.recent(5).0, 10, "minute 0 has left the window");
        w.record(9, |c| c.0 += 100);
        assert_eq!(w.slots.len(), 1, "expired slots are freed on record");
        assert_eq!(w.total.0, 111, "the cumulative total keeps everything");
    }

    #[test]
    fn failures_are_counted_but_not_timed() {
        let perf = PerfRecorder::new();
        perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Success));
        perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Failure));
        perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Aborted));

        let report = perf.report(0, 0, 0);
        let s = &report.op_summary[0].total;
        assert_eq!((s.ok, s.failed, s.aborted), (1, 1, 1));
        assert!(s.p50_us.is_some());
        assert_eq!(report.op_summary[0].recent.ok, 1);
    }

    #[test]
    fn meter_breakdown_reaches_the_record() {
        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        meter.add_receive(Duration::from_millis(1));
        meter.add_backend(Duration::from_millis(2));
        meter.add_delivery(Duration::from_millis(3));
        meter.instances(4);
        meter.bytes(5000);
        meter.first();
        let first = meter.0.first_us.load(Ordering::Relaxed);
        meter.first();
        assert_eq!(meter.0.first_us.load(Ordering::Relaxed), first, "only the first call counts");
        std::thread::sleep(Duration::from_millis(10));
        perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

        let op = &perf.report(0, 0, 0).ops[0];
        assert_eq!((op.receive_us, op.backend_us, op.delivery_us), (1000, 2000, 3000));
        assert_eq!(op.gateway_us, op.total_us - 6000);
        assert_eq!((op.instances, op.bytes), (4, 5000));
        assert!(op.first_us.is_some());
        assert_eq!(op.kind, "c_get");
        assert_eq!(op.protocol, "dimse");
    }

    #[test]
    fn cursors_return_only_newer_rows_until_a_reset() {
        let perf = PerfRecorder::new();
        for _ in 0..3 {
            perf.record_op(&OpMeter::start(), done(OpKind::Stow, Outcome::Success));
        }
        let first = perf.report(0, 0, 0);
        assert_eq!(first.ops.len(), 3);
        assert_eq!(first.op_seq, 3);
        assert!(perf.report(3, 0, 0).ops.is_empty());
        assert_eq!(perf.report(2, 0, 0).ops.len(), 1);

        perf.reset();
        perf.record_op(&OpMeter::start(), done(OpKind::Stow, Outcome::Success));
        let after = perf.report(3, 0, 0);
        assert_eq!(after.generation, 1);
        assert_eq!(after.ops.len(), 1, "a stale generation gets the whole current set");
        assert_eq!(after.ops[0].seq, 1);
        assert_eq!(after.op_summary[0].total.ok, 1);
    }

    #[test]
    fn ring_keeps_the_newest_operations() {
        let perf = PerfRecorder::new();
        for _ in 0..(MAX_OPS + 5) {
            perf.record_op(&OpMeter::start(), done(OpKind::CEcho, Outcome::Success));
        }
        let report = perf.report(0, 0, 0);
        assert_eq!(report.ops.len(), MAX_OPS);
        assert_eq!(report.ops[0].seq, 6);
        assert_eq!(report.op_summary[0].total.ok, (MAX_OPS + 5) as u64, "aggregates are not capped");
    }

    /// The gateway's own C-STORE associations count their C-STOREs, file no
    /// operations, and stay out of the inbound summary.
    #[test]
    fn outbound_associations_are_kept_apart() {
        let perf = Arc::new(PerfRecorder::new());
        {
            let mut assoc = AssocMeter::outbound(Arc::clone(&perf), 3, "10.0.0.1:104".into(), "DEST");
            assoc.established("DEST");
            assoc.stored(Some(100));
            assoc.stored(None);
            assoc.set_outcome(AssocOutcome::Released);
        }
        {
            let mut busy = AssocMeter::outbound(Arc::clone(&perf), 4, "10.0.0.1:104".into(), "DEST");
            busy.set_outcome(AssocOutcome::PeerBusy);
        }

        let report = perf.report(0, 0, 0);
        assert!(report.ops.is_empty());
        let a = &report.assocs[0];
        assert_eq!((a.direction.as_str(), a.peer_aet.as_str()), ("out", "DEST"));
        assert_eq!((a.ops, a.instances, a.bytes), (2, 1, 100));
        let busy = &report.assocs[1];
        assert_eq!((busy.outcome.as_str(), busy.peer_aet.as_str()), ("peer_busy", "DEST"));
        assert_eq!((report.out_assoc_summary.total.released, report.out_assoc_summary.total.failed), (1, 1));
        assert_eq!((report.assoc_summary.total.released, report.assoc_summary.total.failed), (0, 0));
    }

    #[test]
    fn dropping_an_association_meter_records_it() {
        let perf = Arc::new(PerfRecorder::new());
        {
            let mut assoc = AssocMeter::start(Arc::clone(&perf), 7, "127.0.0.1:1".into(), "archive");
            assoc.established("SCU");
            let op = OpMeter::start();
            op.instances(2);
            op.bytes(100);
            assoc.record(&op, OpKind::CStore, 0x0000);
            assoc.record(&OpMeter::start(), OpKind::CStore, 0xA700);
            assoc.set_outcome(AssocOutcome::Released);
        }
        {
            let _never = AssocMeter::start(Arc::clone(&perf), 8, "127.0.0.1:2".into(), "archive");
        }

        let report = perf.report(0, 0, 0);
        assert_eq!(report.assocs.len(), 2);
        let a = &report.assocs[0];
        assert_eq!((a.assoc_id, a.ops, a.instances, a.bytes), (7, 2, 2, 100));
        assert_eq!(a.outcome, "released");
        assert_eq!(a.direction, "in");
        assert_eq!(a.peer_aet, "SCU");
        assert!(a.setup_us.is_some());
        assert_eq!(report.assocs[1].outcome, "negotiation_failed");
        assert_eq!(report.assoc_summary.total.released, 1);
        assert_eq!(report.assoc_summary.total.failed, 1);

        let ops = &report.ops;
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].peer, "SCU");
        assert_eq!(ops[0].assoc_id, Some(7));
        assert_eq!(ops[1].outcome, "failure");
    }

    #[tokio::test]
    async fn archive_phases_are_timed_only_inside_a_backend_call() {
        let perf = PerfRecorder::new();

        let meter = OpMeter::start();
        meter
            .backend(async {
                let phases = ArchivePhases::current();
                let inner = phases.clone();
                phases
                    .spawn_blocking(move || inner.db(|| std::thread::sleep(Duration::from_millis(2))))
                    .await
                    .unwrap();
                // Work after the join is not pickup time. Long enough to stand
                // out from the coarse (~15.6 ms) timer wake-ups on Windows.
                phases.file(|| std::thread::sleep(Duration::from_millis(40)));
            })
            .await;
        // A result handed over that the operation's task is slow to pick up.
        meter
            .backend(async {
                ArchivePhases::current().handoff();
                tokio::time::sleep(Duration::from_millis(4)).await;
            })
            .await;
        perf.record_op(&meter, done(OpKind::WadoInstance, Outcome::Success));

        // Outside a backend call there is nobody to attribute the work to.
        let untouched = OpMeter::start();
        ArchivePhases::current().db(|| std::thread::sleep(Duration::from_millis(1)));
        perf.record_op(&untouched, done(OpKind::WadoInstance, Outcome::Success));

        let report = perf.report(0, 0, 0);
        let archive = report.ops[0].archive.as_ref().expect("phases recorded");
        assert!(archive.db_us >= 2000, "db {}", archive.db_us);
        assert!(archive.file_us >= 40_000, "file {}", archive.file_us);
        assert!(
            (4000..40_000).contains(&archive.resume_us),
            "pickup covers the slow wake only, not the file work: {}",
            archive.resume_us
        );
        assert!(
            report.ops[0].backend_us
                >= archive.db_us + archive.file_us + archive.queue_us + archive.resume_us,
            "the phases are part of the backend wait"
        );
        assert!(report.ops[1].archive.is_none());
        let stats = &report.op_summary[0].total;
        assert!(stats.mean_db_us.unwrap() >= 2000, "averaged over the timed operation only");
    }

    #[test]
    fn details_name_the_scope_and_the_sop_classes_moved() {
        const RT_DOSE: &str = "1.2.840.10008.5.1.4.1.1.481.2";
        const RT_PLAN: &str = "1.2.840.10008.5.1.4.1.1.481.5";
        let perf = PerfRecorder::new();

        let single = OpMeter::start();
        single.scope(Some("1.2.3"), Some(" "), Some("*"));
        single.instance(RT_DOSE, "1.2.3.4.1");
        perf.record_op(&single, done(OpKind::WadoSeries, Outcome::Success));

        let many = OpMeter::start();
        many.scope_id(&InstanceId::Study { study_uid: "1.2.3".into() });
        many.instance(RT_DOSE, "1.2.3.4.1");
        many.instance(RT_PLAN, "1.2.3.4.2");
        many.instance(RT_DOSE, "1.2.3.4.3");
        perf.record_op(&many, done(OpKind::CGet, Outcome::Success));

        let ops = perf.report(0, 0, 0).ops;
        let (single, many) = (&ops[0], &ops[1]);
        assert_eq!(single.study_uid.as_deref(), Some("1.2.3"));
        assert_eq!(single.series_uid, None, "a blank key is not a scope");
        assert_eq!(single.sop_instance_uid.as_deref(), Some("1.2.3.4.1"), "the only instance moved");
        assert_eq!(single.sop_classes[0].name, "RT Dose Storage");

        assert_eq!(many.sop_instance_uid, None, "no single instance to name");
        assert_eq!(many.instances, 3);
        let classes: Vec<(&str, u64)> =
            many.sop_classes.iter().map(|c| (c.name.as_str(), c.count)).collect();
        assert_eq!(classes, [("RT Dose Storage", 2), ("RT Plan Storage", 1)]);
    }

    #[test]
    fn kinds_match_the_table_the_config_editors_offer() {
        use crate::config::PERF_OPERATIONS;
        assert_eq!(OpKind::ALL.len(), PERF_OPERATIONS.len());
        for (i, (kind, op)) in OpKind::ALL.iter().zip(PERF_OPERATIONS).enumerate() {
            assert_eq!(kind.index(), i, "ALL is in declaration order");
            assert_eq!((kind.id(), kind.label()), (op.id, op.label));
            assert_eq!(OpKind::from_id(op.id), Some(*kind));
        }
    }

    #[test]
    fn an_unrecorded_kind_leaves_no_trace_but_still_counts_on_its_association() {
        let perf = Arc::new(PerfRecorder::new());
        let unknown = perf.configure(&["c_echo".to_string(), "nonsense".to_string()]);
        assert_eq!(unknown, ["nonsense"]);
        {
            let mut assoc = AssocMeter::start(Arc::clone(&perf), 1, "127.0.0.1:1".into(), "archive");
            assoc.established("SCU");
            assoc.record(&OpMeter::start(), OpKind::CEcho, 0x0000);
            assoc.record(&OpMeter::start(), OpKind::CFind, 0x0000);
            assoc.set_outcome(AssocOutcome::Released);
        }

        let report = perf.report(0, 0, 0);
        assert_eq!(report.ops.len(), 1);
        assert_eq!(report.ops[0].kind, "c_find");
        assert!(report.op_summary.iter().all(|s| s.kind != "c_echo"));
        assert_eq!(report.assocs[0].ops, 2, "the association still carried both");
        let echo = report.kinds.iter().find(|k| k.kind == "c_echo").unwrap();
        assert!(!echo.recorded && echo.excluded_in_config);

        perf.set_recorded(OpKind::CEcho, true);
        perf.record_op(&OpMeter::start(), done(OpKind::CEcho, Outcome::Success));
        let report = perf.report(0, 0, 0);
        assert_eq!(report.ops.len(), 2, "switched back on until the next restart");
        let echo = report.kinds.iter().find(|k| k.kind == "c_echo").unwrap();
        assert!(echo.recorded && echo.excluded_in_config);
    }

    // ── DICOMweb backend requests ──────────────────────────────────────────

    /// A request made in `meter`'s backend call, finished by `finish`.
    async fn request(meter: &OpMeter, kind: RequestKind, finish: impl FnOnce(&mut BackendRequest)) {
        meter
            .backend(async {
                let mut request = BackendRequest::current(kind);
                request.target("GET", "http://pacs/dicomweb", "http://pacs/dicomweb/studies", &[]);
                finish(&mut request);
            })
            .await;
    }

    fn ok(request: &mut BackendRequest) {
        request.responded(200);
        request.complete();
    }

    /// Parallel downloads count the wall time they cover once, and stay part
    /// of the backend wait around them.
    #[tokio::test]
    async fn overlapping_requests_count_each_phase_once() {
        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        meter
            .backend(async {
                let download = || async {
                    let mut request = BackendRequest::current(RequestKind::Wado);
                    request.attempt(tokio::time::sleep(Duration::from_millis(10))).await;
                    request.responded(200);
                    request.download(tokio::time::sleep(Duration::from_millis(60))).await;
                    request.received(1000);
                    request.complete();
                };
                tokio::join!(download(), download(), download());
            })
            .await;
        perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

        let op = &perf.report(0, 0, 0).ops[0];
        let dw = op.dicomweb.as_ref().expect("DICOMweb phases recorded");
        assert!((60_000..150_000).contains(&dw.download_us), "three overlapping 60 ms downloads: {}", dw.download_us);
        assert!((10_000..50_000).contains(&dw.server_us), "server {}", dw.server_us);
        assert_eq!((dw.requests, dw.bytes_in, dw.retries), (3, 3000, 0));
        assert!(op.backend_us >= dw.download_us + dw.server_us);
        assert_eq!(op.request_rows, 3);
        assert!(op.archive.is_none());
    }

    #[tokio::test]
    async fn outside_an_operation_nothing_is_timed() {
        let mut request = BackendRequest::current(RequestKind::Qido);
        request.target("GET", "http://pacs", "http://pacs/studies", &[]);
        request.attempt(async {}).await;
        request.responded(200);
        request.received(10);
        request.complete();
        assert!(request.0.is_none());

        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        meter.backend(async {}).await;
        perf.record_op(&meter, done(OpKind::CFind, Outcome::Success));
        let report = perf.report(0, 0, 0);
        assert!(report.ops[0].dicomweb.is_none());
        assert!(report.request_summary.is_empty());
    }

    #[tokio::test]
    async fn carry_and_scoped_make_the_meter_current_elsewhere() {
        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        // A task spawned inside the backend call keeps the meter.
        meter
            .backend(async {
                let task = tokio::spawn(carry(async {
                    let mut request = BackendRequest::current(RequestKind::Wado);
                    ok(&mut request);
                }));
                task.await.unwrap();
            })
            .await;
        // Scoped: timed for the operation, but not backend time.
        let backend_before = meter.0.backend_us.load(Ordering::Relaxed);
        meter
            .scoped(async {
                let mut request = BackendRequest::current(RequestKind::Qido);
                request.attempt(tokio::time::sleep(Duration::from_millis(20))).await;
                ok(&mut request);
            })
            .await;
        assert_eq!(meter.0.backend_us.load(Ordering::Relaxed), backend_before, "scoped adds no backend time");
        // Outside a metered call a spawned task has nobody to time for.
        tokio::spawn(carry(async { assert!(BackendRequest::current(RequestKind::Wado).0.is_none()) }))
            .await
            .unwrap();

        perf.record_op(&meter, done(OpKind::CMove, Outcome::Success));
        let op = &perf.report(0, 0, 0).ops[0];
        let dw = op.dicomweb.as_ref().unwrap();
        assert_eq!(dw.requests, 2, "the carried request and the scoped one");
        assert!(dw.server_us >= 20_000, "server {}", dw.server_us);
    }

    #[tokio::test]
    async fn rows_keep_failed_and_retried_requests_then_the_slowest() {
        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        request(&meter, RequestKind::Wado, |r| {
            r.responded(404);
        })
        .await;
        meter
            .backend(async {
                let mut r = BackendRequest::current(RequestKind::Qido);
                r.retry_pause(async {}).await;
                ok(&mut r);
            })
            .await;
        // One slow clean request among many fast ones.
        meter
            .backend(async {
                let mut r = BackendRequest::current(RequestKind::Wado);
                r.download(tokio::time::sleep(Duration::from_millis(20))).await;
                ok(&mut r);
            })
            .await;
        for _ in 0..(MAX_ROWS_PER_OP + 10) {
            request(&meter, RequestKind::Wado, ok).await;
        }
        request(&meter, RequestKind::Wado, |r| r.responded(200)).await; // body never read
        perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

        let op = &perf.report(0, 0, 0).ops[0];
        assert_eq!(op.dicomweb.as_ref().unwrap().requests, MAX_ROWS_PER_OP as u64 + 14);
        let rows = perf.op_requests(op.seq, 0).unwrap();
        assert_eq!(rows.rows.len(), MAX_ROWS_PER_OP);
        assert_eq!(rows.rows_dropped, 14);
        let outcomes: Vec<&str> = rows.rows.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(outcomes.iter().filter(|o| **o == "failed").count(), 1);
        assert_eq!(outcomes.iter().filter(|o| **o == "aborted").count(), 1);
        assert!(rows.rows.iter().any(|r| r.retries == 1), "the retried request is kept");
        assert!(
            rows.rows.iter().any(|r| r.done_us - r.queued_us >= 20_000),
            "the slowest clean request is kept"
        );
        assert!(rows.rows.windows(2).all(|w| w[0].queued_us <= w[1].queued_us), "sorted by start");
        assert_eq!(rows.rows[0].path, "/studies");

        let summary = &perf.report(0, 0, 0).request_summary;
        let wado = summary.iter().find(|s| s.kind == "wado").unwrap();
        assert_eq!((wado.total.count, wado.total.failed, wado.total.aborted), (MAX_ROWS_PER_OP as u64 + 13, 1, 1));
        let qido = summary.iter().find(|s| s.kind == "qido").unwrap();
        assert_eq!((qido.total.count, qido.total.retried), (1, 1));
        assert_eq!(qido.recent.count, 1);
        assert_eq!(summary[0].kind, "qido", "in declaration order");
    }

    #[tokio::test]
    async fn the_row_budget_evicts_the_oldest_operations_first() {
        let perf = PerfRecorder::new();
        let ops_per_budget = MAX_HELD_ROWS / MAX_ROWS_PER_OP;
        for _ in 0..ops_per_budget + 2 {
            let meter = OpMeter::start();
            for _ in 0..MAX_ROWS_PER_OP {
                request(&meter, RequestKind::Wado, ok).await;
            }
            perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));
        }
        let report = perf.report(0, 0, 0);
        let evicted: Vec<bool> = report.ops.iter().map(|op| op.rows_evicted).collect();
        assert_eq!(evicted[..2], [true, true]);
        assert!(evicted[2..].iter().all(|e| !e));
        assert_eq!(report.ops[0].request_rows, 0);
        assert!(report.ops[0].dicomweb.is_some(), "phases and counters stay");
        let first = perf.op_requests(report.ops[0].seq, 0).unwrap();
        assert!(first.rows_evicted && first.rows.is_empty());
        assert_eq!(first.requests, MAX_ROWS_PER_OP as u64);
        assert_eq!(perf.lock().held_rows, MAX_HELD_ROWS);

        // Operations leaving the ring release their rows.
        for _ in 0..MAX_OPS {
            perf.record_op(&OpMeter::start(), done(OpKind::CEcho, Outcome::Success));
        }
        assert_eq!(perf.lock().held_rows, 0);

        perf.reset();
        assert!(perf.op_requests(report.ops[5].seq, 0).is_none(), "gone after a reset");
        assert!(perf.report(0, 0, 0).request_summary.is_empty());
    }

    #[tokio::test]
    async fn an_upload_is_timed_apart_from_the_server() {
        let perf = PerfRecorder::new();
        let meter = OpMeter::start();
        meter
            .backend(async {
                let mut request = BackendRequest::current(RequestKind::Stow);
                let chunks = futures_util::stream::iter([
                    Ok::<Bytes, std::io::Error>(Bytes::from_static(b"12345")),
                    Ok(Bytes::from_static(b"678")),
                ])
                .then(|chunk| async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    chunk
                });
                let mut body = std::pin::pin!(request.upload(chunks));
                request
                    .uploading(async {
                        while body.next().await.is_some() {}
                        // The server thinking once it has the whole body.
                        tokio::time::sleep(Duration::from_millis(30)).await;
                    })
                    .await;
                ok(&mut request);
            })
            .await;
        perf.record_op(&meter, done(OpKind::CStore, Outcome::Success));

        let op = &perf.report(0, 0, 0).ops[0];
        let dw = op.dicomweb.as_ref().unwrap();
        assert!((40_000..70_000).contains(&dw.upload_us), "upload {}", dw.upload_us);
        assert!((30_000..60_000).contains(&dw.server_us), "server {}", dw.server_us);
        assert_eq!(dw.bytes_out, 8);
        let row = &perf.op_requests(op.seq, 0).unwrap().rows[0];
        assert_eq!(row.bytes_out, 8);
        assert!(row.uploaded_us.unwrap() < row.headers_us.unwrap());
    }

    #[test]
    fn query_values_are_redacted() {
        let query = [
            ("00100010".to_string(), "Doe^John".to_string()),
            ("limit".to_string(), "10".to_string()),
            ("includefield".to_string(), "00081030".to_string()),
        ];
        assert_eq!(redacted_query(&query), "00100010&limit=10&includefield=00081030");
    }

    #[test]
    fn statuses_map_to_outcomes() {
        assert_eq!(Outcome::from_dimse_status(0x0000), Outcome::Success);
        assert_eq!(Outcome::from_dimse_status(0xB000), Outcome::Warning);
        assert_eq!(Outcome::from_dimse_status(0x0107), Outcome::Warning);
        assert_eq!(Outcome::from_dimse_status(0xC000), Outcome::Failure);
        assert_eq!(Outcome::from_http_status(202, OpKind::Stow), Outcome::Warning);
        assert_eq!(Outcome::from_http_status(204, OpKind::WadoStudy), Outcome::Success);
        assert_eq!(Outcome::from_http_status(404, OpKind::Delete), Outcome::Failure);
    }
}
