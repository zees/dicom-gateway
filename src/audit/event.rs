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
//! Audit events as the gateway sees them, before any wire format.
//!
//! The variants follow the DICOM audit messages of PS3.15 A.5.3 one to one;
//! [`super::encode`] maps them onto the XML. Every event carries the time it
//! was *created*, so a message that waits in a spool keeps its real time.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

/// `EventOutcomeIndicator`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// Part of the operation failed, e.g. some C-STORE sub-operations.
    MinorFailure,
    /// The operation failed or was abandoned.
    SeriousFailure,
    /// Not used by the gateway itself; kept so a parsed foreign message
    /// (plan 44) maps back without loss.
    MajorFailure,
}

impl Outcome {
    pub fn code(self) -> u8 {
        match self {
            Outcome::Success => 0,
            Outcome::MinorFailure => 4,
            Outcome::SeriousFailure => 8,
            Outcome::MajorFailure => 12,
        }
    }
}

/// `EventActionCode` for events that act on data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataAction {
    Create,
    Read,
    Update,
    Delete,
}

impl DataAction {
    pub fn code(self) -> char {
        match self {
            DataAction::Create => 'C',
            DataAction::Read => 'R',
            DataAction::Update => 'U',
            DataAction::Delete => 'D',
        }
    }
}

/// A participant: a DICOM peer, an HTTP client, an admin user, the gateway.
///
/// `user_id` is what the gateway *verified* where it verified anything (a JWT
/// subject, a certificate subject); otherwise the AE title or the process
/// name. `user_name` is only ever set from a verified identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub user_id: String,
    pub ae_title: Option<String>,
    pub user_name: Option<String>,
    /// IP address or host name of the participant's network access point.
    pub address: Option<String>,
}

impl Actor {
    /// A DICOM node known by its AE title, optionally with an identity the
    /// gateway verified for it (token subject or certificate subject).
    pub fn dicom_node(ae_title: &str, address: Option<String>, verified: Option<String>) -> Self {
        Actor {
            user_id: verified.clone().unwrap_or_else(|| ae_title.to_string()),
            ae_title: Some(ae_title.to_string()),
            user_name: verified,
            address,
        }
    }

    /// An HTTP client: the verified identity when there is one, else its
    /// address, which is all that is known about it.
    pub fn http_client(address: String, verified: Option<String>) -> Self {
        Actor {
            user_id: verified.clone().unwrap_or_else(|| address.clone()),
            ae_title: None,
            user_name: verified,
            address: Some(address),
        }
    }

    /// A process inside the gateway acting on its own, such as a pipeline
    /// script.
    pub fn process(name: String) -> Self {
        Actor { user_id: name, ae_title: None, user_name: None, address: None }
    }

    /// The scripted pipeline of `ae_title` (plan 33).
    pub fn pipeline(ae_title: &str) -> Self {
        Actor::process(format!("pipeline {ae_title}"))
    }

    /// A logged-in (or would-be) admin UI user.
    pub fn person(name: &str, address: Option<String>) -> Self {
        Actor { user_id: name.to_string(), ae_title: None, user_name: Some(name.to_string()), address }
    }
}

/// Which participant of a [`Leg`] asked for the operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requestor {
    Source,
    Destination,
    /// Neither end: e.g. the C-MOVE caller on the leg from the gateway to the
    /// move destination.
    Other(Actor),
}

/// The two ends of one hop of a transfer or query, plus who asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leg {
    pub source: Actor,
    pub destination: Actor,
    pub requestor: Requestor,
    /// The credential the gateway presented on this hop when it was not the
    /// requestor's own: the backend fallback token (plans 17 and 40). Listed
    /// as a further participant, never as the requestor.
    pub credential: Option<Actor>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PatientRef {
    pub id: String,
    /// Issuer of Patient ID (0010,0021), or the universal entity ID of
    /// (0010,0024) when that is an OID.
    pub issuer: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StudyRef {
    pub study_uid: String,
    pub patient: Option<PatientRef>,
    pub accession: Option<String>,
    /// SOP Class UID → number of instances.
    pub sop_classes: BTreeMap<String, u32>,
}

impl StudyRef {
    pub fn new(study_uid: &str) -> Self {
        StudyRef { study_uid: study_uid.to_string(), patient: None, accession: None, sop_classes: BTreeMap::new() }
    }
}

/// The query of a Query event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryPayload {
    /// The C-FIND identifier as encoded on the wire, or a QIDO-RS / FHIR
    /// query string as UTF-8.
    pub bytes: Vec<u8>,
    /// Transfer syntax of `bytes` for a DIMSE query; `None` for HTTP.
    pub transfer_syntax: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Start,
    Stop,
}

/// The Security Alert event type codes the gateway emits (DCM 110126…).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertKind {
    NodeAuthentication,
    NetworkConfiguration,
    SecurityConfiguration,
    SoftwareConfiguration,
    UseOfRestrictedFunction,
    AuditRecordingStopped,
    AuditRecordingStarted,
}

/// What a Security Alert is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertSubject {
    /// A network node, by address.
    Node(String),
    /// A resource, by URI or path (a config file, an admin route).
    Uri(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    ApplicationActivity {
        action: AppAction,
        /// The gateway process itself.
        application: Actor,
        /// Who started or stopped it, when known.
        launcher: Option<Actor>,
    },
    SecurityAlert {
        kind: AlertKind,
        outcome: Outcome,
        reporter: Actor,
        /// The party that caused the alert, when known (the failing peer).
        performer: Option<Actor>,
        subject: AlertSubject,
        detail: String,
    },
    UserAuthentication {
        logout: bool,
        outcome: Outcome,
        user: Actor,
        /// The node that authenticated the user: the gateway.
        authenticator: Actor,
    },
    Query {
        leg: Leg,
        outcome: Outcome,
        sop_class: String,
        query: QueryPayload,
        patient: Option<PatientRef>,
    },
    BeginTransferring {
        leg: Leg,
        studies: Vec<StudyRef>,
    },
    InstancesTransferred {
        leg: Leg,
        action: DataAction,
        outcome: Outcome,
        studies: Vec<StudyRef>,
    },
    InstancesAccessed {
        action: DataAction,
        outcome: Outcome,
        actor: Actor,
        studies: Vec<StudyRef>,
    },
    PatientRecord {
        action: DataAction,
        outcome: Outcome,
        actor: Actor,
        /// One patient, or two for a merge (old, new).
        patients: Vec<PatientRef>,
    },
    /// Reading the audit log itself (plan 44).
    AuditLogUsed {
        outcome: Outcome,
        user: Actor,
        log_uri: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub time: DateTime<Utc>,
    pub kind: EventKind,
}

impl AuditEvent {
    pub fn now(kind: EventKind) -> Self {
        AuditEvent { time: Utc::now(), kind }
    }
}

// ── Sink ──────────────────────────────────────────────────────────────────────

/// Handle call sites emit through. Cheap to clone; [`AuditSink::noop`] when
/// auditing is off, so call sites need no `if`.
#[derive(Clone)]
pub struct AuditSink {
    tx: Option<mpsc::Sender<AuditEvent>>,
    dropped: Arc<AtomicU64>,
}

impl AuditSink {
    pub fn noop() -> Self {
        AuditSink { tx: None, dropped: Arc::new(AtomicU64::new(0)) }
    }

    /// A sink and the receiving end the sender task reads from.
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<AuditEvent>) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (AuditSink { tx: Some(tx), dropped: Arc::new(AtomicU64::new(0)) }, rx)
    }

    pub fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// Queue `event` without waiting. A full queue drops it and counts the
    /// loss; the sender reports the count in a Security Alert once it is
    /// draining again.
    pub fn emit(&self, event: AuditEvent) {
        let Some(tx) = &self.tx else { return };
        match tx.try_send(event) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            // The sender has shut down; nothing is listening any more.
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Events dropped since the last call.
    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }

    /// The loss counter itself, for the writer, which must not hold a sink:
    /// a sink keeps the channel open.
    pub fn drop_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.dropped)
    }
}

// ── Scope ─────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct StudyTally {
    study: Option<StudyRef>,
    succeeded: u32,
    failed: u32,
    /// Begin Transferring was emitted for it.
    begun: bool,
}

/// Collects the instances of one association or request and emits one
/// Instances Transferred / Accessed message per study.
///
/// Dropping a scope without [`AuditScope::finish`] still emits, with outcome
/// serious failure: an early return or a panic in a handler leaves a record.
pub struct AuditScope {
    sink: AuditSink,
    template: ScopeTemplate,
    studies: BTreeMap<String, StudyTally>,
    abandoned: bool,
    /// Emit Begin Transferring when a study's first instance is added: the
    /// gateway is the sending side of this leg.
    announce: bool,
}

/// What the collected studies are reported as.
#[derive(Debug, Clone)]
pub enum ScopeTemplate {
    Transferred { leg: Box<Leg>, action: DataAction },
    Accessed { actor: Actor, action: DataAction },
}

impl AuditScope {
    pub fn new(sink: &AuditSink, template: ScopeTemplate) -> Self {
        AuditScope { sink: sink.clone(), template, studies: BTreeMap::new(), abandoned: true, announce: false }
    }

    /// Also emit Begin Transferring per study, as its first instance is added.
    /// Only for a [`ScopeTemplate::Transferred`] leg the gateway sends on.
    pub fn announcing(mut self) -> Self {
        self.announce = true;
        self
    }

    /// Count one instance. A failed instance is not counted under its SOP
    /// class, only in the study's outcome; neither is one whose class is not
    /// known (`""`, bulk data and frames fetched by UID).
    pub fn add(
        &mut self,
        study_uid: &str,
        sop_class: &str,
        patient: Option<&PatientRef>,
        accession: Option<&str>,
        ok: bool,
    ) {
        if !self.sink.is_enabled() {
            return;
        }
        let tally = self.studies.entry(study_uid.to_string()).or_default();
        let study = tally.study.get_or_insert_with(|| StudyRef::new(study_uid));
        if study.patient.is_none() {
            study.patient = patient.cloned();
        }
        if study.accession.is_none() {
            study.accession = accession.filter(|a| !a.is_empty()).map(str::to_string);
        }
        // Begun by the first instance that actually went out.
        if ok
            && !tally.begun
            && self.announce
            && let ScopeTemplate::Transferred { leg, .. } = &self.template
        {
            tally.begun = true;
            let begun = StudyRef { sop_classes: BTreeMap::new(), ..study.clone() };
            self.sink.emit(AuditEvent::now(EventKind::BeginTransferring { leg: (**leg).clone(), studies: vec![begun] }));
        }
        if ok {
            if !sop_class.is_empty() {
                *study.sop_classes.entry(sop_class.to_string()).or_insert(0) += 1;
            }
            tally.succeeded += 1;
        } else {
            tally.failed += 1;
        }
    }

    /// Emit the collected studies with the outcome each one earned.
    pub fn finish(mut self) {
        self.mark_complete();
        // Drop does the emitting.
    }

    /// The operation ended normally; whenever the scope is dropped, each
    /// study gets the outcome it earned rather than serious failure.
    pub fn mark_complete(&mut self) {
        self.abandoned = false;
    }

    fn emit_all(&mut self) {
        for (_, tally) in std::mem::take(&mut self.studies) {
            let Some(study) = tally.study else { continue };
            let outcome = if self.abandoned {
                Outcome::SeriousFailure
            } else if tally.failed == 0 {
                Outcome::Success
            } else if tally.succeeded == 0 {
                Outcome::SeriousFailure
            } else {
                Outcome::MinorFailure
            };
            let kind = match &self.template {
                ScopeTemplate::Transferred { leg, action } => EventKind::InstancesTransferred {
                    leg: (**leg).clone(),
                    action: *action,
                    outcome,
                    studies: vec![study],
                },
                ScopeTemplate::Accessed { actor, action } => EventKind::InstancesAccessed {
                    action: *action,
                    outcome,
                    actor: actor.clone(),
                    studies: vec![study],
                },
            };
            self.sink.emit(AuditEvent::now(kind));
        }
    }
}

impl Drop for AuditScope {
    fn drop(&mut self) {
        self.emit_all();
    }
}

/// An [`AuditScope`] shared with tasks that finish after the operation's own
/// loop: it emits when the last clone is dropped.
#[derive(Clone)]
pub struct SharedScope(Arc<std::sync::Mutex<AuditScope>>);

impl SharedScope {
    pub fn new(scope: AuditScope) -> Self {
        SharedScope(Arc::new(std::sync::Mutex::new(scope)))
    }

    pub fn add(&self, study_uid: &str, sop_class: &str, patient: Option<&PatientRef>, accession: Option<&str>, ok: bool) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).add(study_uid, sop_class, patient, accession, ok);
    }

    pub fn mark_complete(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).mark_complete();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leg() -> Leg {
        Leg {
            source: Actor::dicom_node("MODALITY", Some("10.0.0.5".into()), None),
            destination: Actor::dicom_node("GATEWAY", Some("10.0.0.1".into()), None),
            requestor: Requestor::Source,
            credential: None,
        }
    }

    fn drain(rx: &mut mpsc::Receiver<AuditEvent>) -> Vec<AuditEvent> {
        let mut out = Vec::new();
        while let Ok(e) = rx.try_recv() {
            out.push(e);
        }
        out
    }

    fn transferred(e: &AuditEvent) -> (&Outcome, &StudyRef) {
        match &e.kind {
            EventKind::InstancesTransferred { outcome, studies, .. } => (outcome, &studies[0]),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn scope_aggregates_one_message_per_study() {
        let (sink, mut rx) = AuditSink::channel(16);
        let patient = PatientRef { id: "P1".into(), issuer: None, name: None };
        let mut scope =
            AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Create });
        for _ in 0..3 {
            scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", Some(&patient), Some("ACC1"), true);
        }
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.481.2", Some(&patient), None, true);
        scope.add("1.2.4", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.finish();

        let events = drain(&mut rx);
        assert_eq!(events.len(), 2);
        let (outcome, study) = transferred(&events[0]);
        assert_eq!(*outcome, Outcome::Success);
        assert_eq!(study.study_uid, "1.2.3");
        assert_eq!(study.accession.as_deref(), Some("ACC1"));
        assert_eq!(study.patient.as_ref().map(|p| p.id.as_str()), Some("P1"));
        assert_eq!(study.sop_classes["1.2.840.10008.5.1.4.1.1.2"], 3);
        assert_eq!(study.sop_classes["1.2.840.10008.5.1.4.1.1.481.2"], 1);
        assert_eq!(transferred(&events[1]).1.study_uid, "1.2.4");
    }

    #[test]
    fn scope_outcome_reflects_failures() {
        let (sink, mut rx) = AuditSink::channel(16);
        let mut scope =
            AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Create });
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, false);
        scope.add("1.2.4", "1.2.840.10008.5.1.4.1.1.2", None, None, false);
        scope.finish();

        let events = drain(&mut rx);
        assert_eq!(*transferred(&events[0]).0, Outcome::MinorFailure);
        assert_eq!(transferred(&events[0]).1.sop_classes["1.2.840.10008.5.1.4.1.1.2"], 1);
        assert_eq!(*transferred(&events[1]).0, Outcome::SeriousFailure);
    }

    #[test]
    fn unfinished_scope_reports_serious_failure() {
        let (sink, mut rx) = AuditSink::channel(16);
        {
            let mut scope =
                AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Read });
            scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        }
        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        assert_eq!(*transferred(&events[0]).0, Outcome::SeriousFailure);
    }

    #[test]
    fn empty_scope_emits_nothing() {
        let (sink, mut rx) = AuditSink::channel(16);
        AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Create }).finish();
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn full_sink_drops_and_counts() {
        let (sink, mut rx) = AuditSink::channel(1);
        let event = || {
            AuditEvent::now(EventKind::ApplicationActivity {
                action: AppAction::Start,
                application: Actor::dicom_node("GATEWAY", None, None),
                launcher: None,
            })
        };
        sink.emit(event());
        sink.emit(event());
        sink.emit(event());
        assert_eq!(sink.take_dropped(), 2);
        assert_eq!(sink.take_dropped(), 0);
        assert_eq!(drain(&mut rx).len(), 1);
    }

    #[test]
    fn shared_scope_emits_when_the_last_clone_goes() {
        let (sink, mut rx) = AuditSink::channel(16);
        let scope = SharedScope::new(AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Create }));
        let late = scope.clone();
        scope.mark_complete();
        drop(scope);
        assert!(drain(&mut rx).is_empty(), "a clone is still out");
        late.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        drop(late);
        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        assert_eq!(*transferred(&events[0]).0, Outcome::Success);
    }

    #[test]
    fn announcing_scope_begins_each_study_once() {
        let (sink, mut rx) = AuditSink::channel(16);
        let mut scope =
            AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Read }).announcing();
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.add("1.2.4", "1.2.840.10008.5.1.4.1.1.2", None, None, false);
        scope.add("1.2.4", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.add("1.2.5", "1.2.840.10008.5.1.4.1.1.2", None, None, false);
        scope.finish();
        let kinds: Vec<&str> = drain(&mut rx)
            .iter()
            .map(|e| match &e.kind {
                EventKind::BeginTransferring { .. } => "begin",
                EventKind::InstancesTransferred { .. } => "transferred",
                _ => "other",
            })
            .collect();
        // 1.2.5 never sent anything, so it has no Begin.
        assert_eq!(kinds, ["begin", "begin", "transferred", "transferred", "transferred"]);
    }

    #[test]
    fn noop_sink_accepts_everything() {
        let sink = AuditSink::noop();
        let mut scope =
            AuditScope::new(&sink, ScopeTemplate::Transferred { leg: Box::new(leg()), action: DataAction::Create });
        scope.add("1.2.3", "1.2.840.10008.5.1.4.1.1.2", None, None, true);
        scope.finish();
        assert!(!sink.is_enabled());
        assert_eq!(sink.take_dropped(), 0);
    }
}
