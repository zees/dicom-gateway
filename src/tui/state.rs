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
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, SystemTime},
};

use crate::{archive::ArchiveStore, backend::{FallbackToken, LearnedClasses}, perf::PerfRecorder};

use super::{http_requests::HttpRequestLog, sop_classes::SopClassCounters};

// ── DIMSE SCP per-association state ───────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum ScpOp {
    Idle,
    CFind,
    CGet,
    CMove,
    CStore,
    CEcho,
}

impl ScpOp {
    pub fn label(&self) -> &'static str {
        match self {
            ScpOp::Idle   => "—",
            ScpOp::CFind  => "C-FIND",
            ScpOp::CGet   => "C-GET",
            ScpOp::CMove  => "C-MOVE",
            ScpOp::CStore => "C-STORE",
            ScpOp::CEcho  => "C-ECHO",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScpAssocEntry {
    pub id:        u64,
    pub peer_addr: String,
    pub peer_aet:  String,
    pub op:        ScpOp,
    /// The most recent operation other than `Idle` — what a closed
    /// association is listed with.
    pub last_op:   ScpOp,
    /// Operations carried so far.
    pub ops:       u32,
    /// What was negotiated; `None` until the association is established.
    pub details:   Option<Arc<AssocDetails>>,
    pub started:   Instant,
}

/// What an inbound association negotiated, kept for the admin UI's
/// association detail view.
#[derive(Clone, Debug, Default)]
pub struct AssocDetails {
    pub called_aet:              String,
    pub tls:                     bool,
    /// Largest PDU the peer accepts.
    pub requestor_max_pdu:       u32,
    /// Largest PDU the gateway accepts.
    pub acceptor_max_pdu:        u32,
    /// e.g. `JWT`; the credential itself is never kept.
    pub user_identity:           Option<&'static str>,
    pub contexts:                Vec<NegotiatedContext>,
    /// SCU/SCP role selections the peer proposed; the gateway confirms them all.
    pub roles:                   Vec<RoleSelection>,
}

#[derive(Clone, Debug)]
pub struct NegotiatedContext {
    pub id:              u8,
    pub abstract_syntax: String,
    /// The chosen transfer syntax; `None` when the context was rejected.
    pub transfer_syntax: Option<String>,
    /// `accepted`, `user_rejection`, `no_reason`, `abstract_syntax_not_supported`
    /// or `transfer_syntaxes_not_supported`.
    pub result:          &'static str,
}

#[derive(Clone, Debug)]
pub struct RoleSelection {
    pub sop_class_uid: String,
    pub scu:           bool,
    pub scp:           bool,
}

/// How long a closed association stays listed. Most last well under a second,
/// far too short to ever be seen in a list of open ones.
pub const CLOSED_ASSOC_RETENTION: Duration = Duration::from_secs(5 * 60);

/// Caps the closed list under a burst of associations.
const MAX_CLOSED_ASSOCS: usize = 500;

#[derive(Clone, Debug)]
pub struct ClosedScpAssoc {
    pub id:        u64,
    pub peer_addr: String,
    pub peer_aet:  String,
    pub last_op:   ScpOp,
    pub ops:       u32,
    pub details:   Option<Arc<AssocDetails>>,
    pub duration:  Duration,
    pub closed:    Instant,
}

// ── Transfer history entries ──────────────────────────────────────────────────

/// Protocol over which an instance entered or left the gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferProtocol {
    Dimse,
    DicomWeb,
}

impl TransferProtocol {
    pub fn label(self) -> &'static str {
        match self {
            TransferProtocol::Dimse => "DIMSE",
            TransferProtocol::DicomWeb => "DICOMweb",
        }
    }
}

/// A single DICOM instance that passed through the gateway.
#[derive(Clone, Debug)]
pub struct TransferEntry {
    pub seq:                 u64,
    pub sop_instance_uid:    String,
    pub study_instance_uid:  String,
    pub series_instance_uid: String,
    pub sop_class_uid:       String,
    /// Source AET (incoming) or destination AET (outgoing). Empty for HTTP peers.
    pub peer_aet:            String,
    /// Source address (incoming) or destination address (outgoing).
    pub peer_addr:           String,
    /// True for incoming, false for outgoing — controls dialog labels.
    pub incoming:            bool,
    /// Frontend protocol the instance was received or sent over.
    pub protocol:            TransferProtocol,
    pub time:                SystemTime,
}

// ── Log ring buffer ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

pub struct LogLine {
    /// Monotonic within a process run.  Lets an attached observer ask for
    /// "everything after N" instead of re-fetching the whole ring buffer on
    /// every tick.
    pub seq:     u64,
    pub level:   LogLevel,
    pub message: String,
    pub time:    SystemTime,
}

#[derive(Clone, Debug)]
pub struct FrontendTlsCertInfo {
    pub cert_path: String,
    pub key_path: String,
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub serial: Option<String>,
    pub not_before: Option<String>,
    pub not_after: Option<String>,
    pub sans: Vec<String>,
    pub parse_error: Option<String>,
}

// ── Static config info for display ───────────────────────────────────────────

/// Describes which components are configured, for display in the TUI.
pub struct GatewayConfig {
    /// e.g. "config.toml"
    pub config_name: String,
    /// e.g. "GATEWAY@localhost:11112"
    pub dimse_scp: Option<String>,
    /// e.g. "0.0.0.0:8080"
    pub dicomweb_frontend: Option<String>,
    /// e.g. "/dicomweb"
    pub dicomweb_frontend_path: Option<String>,
    /// Set when fhir.mode = "local": the mount path, e.g. "/fhir".
    pub fhir_frontend_path: Option<String>,
    /// Set when fhir.mode = "remote": the external FHIR server endpoint.
    pub fhir_remote_endpoint: Option<String>,
    /// True when the DIMSE SCP is configured to use TLS.
    pub dimse_tls: bool,
    /// True when the DICOMWeb HTTP frontend is configured to use TLS.
    pub dicomweb_tls: bool,
    /// Parsed X.509 details for the shared frontend TLS certificate.
    pub frontend_tls_cert: Option<FrontendTlsCertInfo>,
    /// e.g. "pacs.example.com:104 / AET PACS / max 4"
    pub dimse_scu: Option<String>,
    /// e.g. "https://dicomweb.example.com/wado"
    pub dicomweb_backend: Option<String>,
    /// e.g. "/var/lib/dicom-gateway/archive"
    pub archive: Option<String>,
    /// True when `[auth]` is configured (JWT authentication enforced).
    pub auth_enabled: bool,
    /// The SOP Classes tab's learned-class sections apply: a DIMSE backend
    /// retrieving by C-GET.
    pub sop_classes_learned: bool,
    /// Its negotiation sections apply: a DIMSE frontend.
    pub sop_classes_negotiation: bool,
}

// ── FHIR subscription event ───────────────────────────────────────────────────

/// Emitted after every successful DICOM instance ingestion.
/// Consumed by the FHIR subscription delivery background task.
#[derive(Clone, Debug)]
pub struct SubscriptionEvent {
    pub study_uid:  String,
    pub series_uid: String,
    pub sop_uid:    String,
    /// The patient data of the study was changed on the Patients page (plan
    /// 32); series and SOP UID are empty. FHIR subscribers are notified; the
    /// change recorder skips it, because the change wrote its own
    /// `PatientUpdated` entries.
    pub patient_update: bool,
}

// ── Central observable state ──────────────────────────────────────────────────

pub struct GatewayState {
    pub cfg:               GatewayConfig,
    pub scp_assocs:        Mutex<Vec<ScpAssocEntry>>,
    /// Recently closed inbound associations, oldest first, kept for
    /// [`CLOSED_ASSOC_RETENTION`].
    pub closed_scp_assocs: Mutex<VecDeque<ClosedScpAssoc>>,
    /// Inbound DICOMweb and FHIR requests, for the Associations tab.
    pub http_requests:     HttpRequestLog,
    pub http_active:       AtomicU32,
    pub scu_active:        AtomicU32,
    pub dw_backend_active: AtomicU32,
    pub archive_active:    AtomicU32,
    pub logs:              Mutex<VecDeque<LogLine>>,
    pub incoming:          Mutex<VecDeque<TransferEntry>>,
    pub outgoing:          Mutex<VecDeque<TransferEntry>>,
    pub next_id:           Arc<AtomicU64>,
    /// Separate from `next_id` so log traffic does not punch gaps in the
    /// transfer sequence numbers the UI displays.
    pub next_log_seq:      AtomicU64,
    /// Set once at startup when the FHIR frontend is active.
    pub subscription_tx:   std::sync::OnceLock<tokio::sync::broadcast::Sender<SubscriptionEvent>>,
    /// Set once at startup when the backend is a local archive. Exposed so the
    /// TUI can list / delete FHIR subscriptions stored in SQLite.
    pub archive_store:     OnceLock<Arc<ArchiveStore>>,
    /// Operation and association timings for the admin Performance tab.
    pub perf:              Arc<PerfRecorder>,
    /// Storage classes the DIMSE frontend refused or could not send back.
    pub sop_classes:       SopClassCounters,
    /// Set once at startup when the backend is DIMSE retrieving by C-GET.
    pub learned_sop_classes: OnceLock<Arc<LearnedClasses>>,
    /// Set once at startup when the backend relays to another server: the
    /// token it falls back on, for the admin API to replace (plan 40).
    pub fallback_token: OnceLock<Arc<FallbackToken>>,
    /// Set once at startup when an audit destination is configured (plan 43).
    pub audit: OnceLock<Arc<crate::audit::context::AuditContext>>,
    /// The stop or restart in progress, and the background work it waits for.
    pub shutdown: crate::shutdown::Shutdown,
}

impl GatewayState {
    pub fn new(cfg: GatewayConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            scp_assocs:        Mutex::new(Vec::new()),
            closed_scp_assocs: Mutex::new(VecDeque::new()),
            http_requests:     HttpRequestLog::default(),
            http_active:       AtomicU32::new(0),
            scu_active:        AtomicU32::new(0),
            dw_backend_active: AtomicU32::new(0),
            archive_active:    AtomicU32::new(0),
            logs:              Mutex::new(VecDeque::with_capacity(1000)),
            incoming:          Mutex::new(VecDeque::new()),
            outgoing:          Mutex::new(VecDeque::new()),
            next_id:           Arc::new(AtomicU64::new(1)),
            next_log_seq:      AtomicU64::new(1),
            subscription_tx:   std::sync::OnceLock::new(),
            archive_store:     OnceLock::new(),
            perf:              Arc::new(PerfRecorder::new()),
            sop_classes:       SopClassCounters::default(),
            learned_sop_classes: OnceLock::new(),
            fallback_token: OnceLock::new(),
            audit: OnceLock::new(),
            shutdown: crate::shutdown::Shutdown::default(),
        })
    }

    /// Register the audit context. No-op on second call.
    pub fn set_audit(&self, audit: Arc<crate::audit::context::AuditContext>) {
        let _ = self.audit.set(audit);
    }

    /// The audit context, or `None` when nothing is audited.
    pub fn audit(&self) -> Option<&Arc<crate::audit::context::AuditContext>> {
        self.audit.get()
    }

    /// Register the archive store with the gateway state. No-op on second call.
    pub fn set_archive_store(&self, store: Arc<ArchiveStore>) {
        let _ = self.archive_store.set(store);
    }

    /// Register the DIMSE backend's learned SOP classes. No-op on second call.
    pub fn set_learned_sop_classes(&self, learned: Arc<LearnedClasses>) {
        let _ = self.learned_sop_classes.set(learned);
    }

    /// Register the relaying backend's fallback token. No-op on second call.
    pub fn set_fallback_token(&self, token: Arc<FallbackToken>) {
        let _ = self.fallback_token.set(token);
    }

    /// Send a subscription event to all registered listeners.
    /// No-op when the FHIR frontend is not active (OnceLock not set).
    pub fn emit_subscription_event(&self, event: SubscriptionEvent) {
        if let Some(tx) = self.subscription_tx.get() {
            let _ = tx.send(event);
        }
    }

    pub fn push_log(&self, level: LogLevel, message: String) {
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        // Numbered under the lock, so lines enter the ring in sequence order: a
        // snapshot's cursor never passes a line that is not in the ring yet.
        let seq = self.next_log_seq.fetch_add(1, Ordering::Relaxed);
        if logs.len() >= 1000 {
            logs.pop_front();
        }
        logs.push_back(LogLine { seq, level, message, time: SystemTime::now() });
    }

    /// Append a log line that originated in another process (the `attach`
    /// client replaying a service's ring buffer), preserving its sequence.
    pub fn push_log_with_seq(&self, seq: u64, level: LogLevel, message: String, time: SystemTime) {
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if logs.len() >= 1000 {
            logs.pop_front();
        }
        logs.push_back(LogLine { seq, level, message, time });
    }

    /// Record an incoming transfer, numbering it — whatever `entry.seq` says.
    pub fn push_incoming(&self, entry: TransferEntry) {
        self.push_transfer(&self.incoming, entry, true);
    }

    /// Record an outgoing transfer, numbering it — whatever `entry.seq` says.
    pub fn push_outgoing(&self, entry: TransferEntry) {
        self.push_transfer(&self.outgoing, entry, true);
    }

    /// Append an incoming transfer that originated in another process (the
    /// `attach` client replaying a snapshot), preserving its sequence.
    pub fn push_incoming_with_seq(&self, entry: TransferEntry) {
        self.push_transfer(&self.incoming, entry, false);
    }

    /// Outgoing counterpart of [`Self::push_incoming_with_seq`].
    pub fn push_outgoing_with_seq(&self, entry: TransferEntry) {
        self.push_transfer(&self.outgoing, entry, false);
    }

    /// Numbered under the queue's lock, so entries enter it in sequence order.
    /// Together with the snapshot reading both queues under both locks, a
    /// client's cursor never passes an entry it has not been sent — as it
    /// could when parallel C-STORE workers numbered first and pushed later.
    fn push_transfer(&self, queue: &Mutex<VecDeque<TransferEntry>>, mut entry: TransferEntry, number: bool) {
        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
        if number {
            entry.seq = self.next_seq();
        }
        if q.len() >= 200 {
            q.pop_front();
        }
        q.push_back(entry);
    }

    pub fn next_seq(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// What a backend needs to file the associations it opens: this state's
    /// recorder and its association-id sequence, so a backend association is
    /// numbered from the same sequence as an inbound one.
    pub fn outbound_assocs(&self) -> crate::perf::OutboundAssocs {
        crate::perf::OutboundAssocs::new(Arc::clone(&self.perf), Arc::clone(&self.next_id))
    }

    /// Register a new inbound DIMSE association. The returned guard removes the
    /// entry from the list when dropped.
    /// An id from the association sequence for a connection turned away before
    /// it became an association — recorded, but never listed as active.
    pub fn refused_scp_assoc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn register_scp_assoc(self: &Arc<Self>, peer_addr: String) -> ScpAssocGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.scp_assocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ScpAssocEntry {
                id,
                peer_addr,
                peer_aet: String::new(),
                op: ScpOp::Idle,
                last_op: ScpOp::Idle,
                ops: 0,
                details: None,
                started: Instant::now(),
            });
        ScpAssocGuard { state: Arc::clone(self), id }
    }

    pub fn inc_http(&self) { self.http_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_http(&self) { self.http_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_scu(&self)  { self.scu_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_scu(&self)  { self.scu_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_dw_backend(&self) { self.dw_backend_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_dw_backend(&self) { self.dw_backend_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_archive(&self) { self.archive_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_archive(&self) { self.archive_active.fetch_sub(1, Ordering::Relaxed); }
}

// ── RAII guard for a single SCP association ───────────────────────────────────

pub struct ScpAssocGuard {
    state: Arc<GatewayState>,
    pub id: u64,
}

impl ScpAssocGuard {
    pub fn gateway_state(&self) -> &Arc<GatewayState> {
        &self.state
    }

    /// Returns `(peer_addr, peer_aet)` for the association this guard tracks.
    pub fn peer_info(&self) -> (String, String) {
        if let Ok(g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter().find(|e| e.id == self.id) {
                return (e.peer_addr.clone(), e.peer_aet.clone());
            }
        (String::new(), String::new())
    }

    pub fn set_aet(&self, aet: impl Into<String>) {
        if let Ok(mut g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter_mut().find(|e| e.id == self.id) {
                e.peer_aet = aet.into();
            }
    }

    pub fn set_details(&self, details: AssocDetails) {
        if let Ok(mut g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter_mut().find(|e| e.id == self.id) {
                e.details = Some(Arc::new(details));
            }
    }

    pub fn set_op(&self, op: ScpOp) {
        if let Ok(mut g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter_mut().find(|e| e.id == self.id) {
                if op != ScpOp::Idle {
                    e.last_op = op.clone();
                    e.ops += 1;
                }
                e.op = op;
            }
    }
}

impl Drop for ScpAssocGuard {
    fn drop(&mut self) {
        let entry = {
            let mut g = self.state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pos) = g.iter().position(|e| e.id == self.id) else { return };
            g.remove(pos)
        };
        let now = Instant::now();
        let mut closed = self
            .state
            .closed_scp_assocs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        prune_closed(&mut closed, now);
        if closed.len() >= MAX_CLOSED_ASSOCS {
            closed.pop_front();
        }
        closed.push_back(ClosedScpAssoc {
            id: entry.id,
            peer_addr: entry.peer_addr,
            peer_aet: entry.peer_aet,
            last_op: entry.last_op,
            ops: entry.ops,
            details: entry.details,
            duration: now.saturating_duration_since(entry.started),
            closed: now,
        });
    }
}

/// Drops closed associations older than [`CLOSED_ASSOC_RETENTION`].
pub fn prune_closed(closed: &mut VecDeque<ClosedScpAssoc>, now: Instant) {
    while closed
        .front()
        .is_some_and(|c| now.saturating_duration_since(c.closed) > CLOSED_ASSOC_RETENTION)
    {
        closed.pop_front();
    }
}
