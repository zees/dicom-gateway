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
//! What call sites need to audit an operation (plan 43 step 3).
//!
//! A relayed transfer has two hops: caller → gateway and gateway → backend.
//! [`TransferAudit`] keeps both, so a handler records an instance once and
//! both legs are reported, each with the same requestor. The frontend handler
//! does this rather than the backend, because only the handler knows who
//! asked.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dicom_core::Tag;
use dicom_object::InMemDicomObject;

use super::repo::AuditLog;
use super::repo::receive::ReceiverStatus;
use super::sender::Forwarder;
use super::event::{
    Actor, AlertKind, AlertSubject, AuditEvent, AuditScope, AuditSink, DataAction, EventKind, Leg, Outcome,
    PatientRef, QueryPayload, Requestor, ScopeTemplate, SharedScope, StudyRef,
};

/// A server known by its URL, as an audit participant: the URL is its
/// identity, its host the network access point.
pub fn url_node(url: &str) -> Actor {
    Actor {
        user_id: url.to_string(),
        ae_title: None,
        user_name: None,
        address: reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)),
    }
}

/// The SOP class a QIDO-RS or FHIR query is recorded under: Study Root
/// Query/Retrieve – FIND, the C-FIND a QIDO-RS search stands for (PS3.18).
pub const QUERY_SOP_CLASS: &str = "1.2.840.10008.5.1.4.1.2.2.1";

/// Audit handle shared by every call site of an instance.
pub struct AuditContext {
    pub sink: AuditSink,
    /// The gateway as a node: its process ID and SCP AE title.
    pub gateway: Actor,
    alerts: AlertLimiter,
    /// The local repository, when there is one (plan 44).
    log: Option<Arc<AuditLog>>,
    /// The syslog sender, when there is one.
    forwarder: Option<Arc<Forwarder>>,
    /// The ITI-20 receiver, when the repository listens (plan 44 part B).
    receiver: Option<Arc<ReceiverStatus>>,
}

/// Peer alerts emitted at most once per kind, peer and [`ALERT_WINDOW`]: a
/// peer retrying a refused handshake must not flood the audit trail. What
/// was held back is counted into the next alert for that peer.
#[derive(Default)]
struct AlertLimiter {
    last: Mutex<HashMap<(AlertKind, String), (Instant, u32)>>,
}

const ALERT_WINDOW: Duration = Duration::from_secs(60);
/// Entries kept before stale ones are pruned.
const ALERT_PEERS: usize = 1024;

impl AlertLimiter {
    /// `Some(n)` when an alert may go out now, `n` being how many were held
    /// back since the last one; `None` to hold this one back.
    fn admit(&self, kind: AlertKind, peer: &str, now: Instant) -> Option<u32> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.len() >= ALERT_PEERS {
            last.retain(|_, (at, held)| now.duration_since(*at) < ALERT_WINDOW || *held > 0);
        }
        match last.get_mut(&(kind, peer.to_string())) {
            Some((at, held)) if now.duration_since(*at) < ALERT_WINDOW => {
                *held += 1;
                None
            }
            Some((at, held)) => {
                let suppressed = std::mem::take(held);
                *at = now;
                Some(suppressed)
            }
            None => {
                last.insert((kind, peer.to_string()), (now, 0));
                Some(0)
            }
        }
    }
}

impl AuditContext {
    pub fn new(sink: AuditSink, gateway: Actor) -> Self {
        AuditContext { sink, gateway, alerts: AlertLimiter::default(), log: None, forwarder: None, receiver: None }
    }

    /// With the receiver whose state the admin page shows.
    pub fn with_receiver(mut self, receiver: Arc<ReceiverStatus>) -> Self {
        self.receiver = Some(receiver);
        self
    }

    pub fn receiver(&self) -> Option<&Arc<ReceiverStatus>> {
        self.receiver.as_ref()
    }

    /// With the local repository the admin page reads.
    pub fn with_log(mut self, log: Arc<AuditLog>) -> Self {
        self.log = Some(log);
        self
    }

    pub fn log(&self) -> Option<&Arc<AuditLog>> {
        self.log.as_ref()
    }

    /// With the syslog sender whose state the admin page shows.
    pub fn with_forwarder(mut self, forwarder: Arc<Forwarder>) -> Self {
        self.forwarder = Some(forwarder);
        self
    }

    pub fn forwarder(&self) -> Option<&Arc<Forwarder>> {
        self.forwarder.as_ref()
    }

    /// `user` read the audit log: `what` says which part (plan 44 design
    /// decision 5). Recorded like any other event, so reading the log leaves
    /// its own trace in it.
    pub fn log_used(&self, user: Actor, what: String) {
        self.sink.emit(AuditEvent::now(EventKind::AuditLogUsed { outcome: Outcome::Success, user, log_uri: what }));
    }

    /// A Security Alert the gateway reports: about `subject`, caused by
    /// `performer` when known.
    pub fn security_alert(
        &self,
        kind: AlertKind,
        outcome: Outcome,
        performer: Option<Actor>,
        subject: AlertSubject,
        detail: String,
    ) {
        let reporter = self.gateway.clone();
        self.sink.emit(AuditEvent::now(EventKind::SecurityAlert { kind, outcome, reporter, performer, subject, detail }));
    }

    /// A failure caused by the network peer `performer` at `peer` (an IP
    /// address): sent at most once a minute per kind and peer, the next one
    /// saying how many were held back.
    pub fn peer_alert(&self, kind: AlertKind, peer: &str, performer: Actor, detail: String) {
        let Some(suppressed) = self.alerts.admit(kind, peer, Instant::now()) else { return };
        let detail = if suppressed > 0 {
            format!("{detail} ({suppressed} more from this peer in the last minute not recorded)")
        } else {
            detail
        };
        self.security_alert(kind, Outcome::MinorFailure, Some(performer), AlertSubject::Node(peer.to_string()), detail);
    }
    /// Instances of `studies` read, changed or deleted by `actor` in the
    /// archive itself, not moved anywhere (DICOM Instances Accessed).
    pub fn accessed(&self, actor: Actor, action: DataAction, outcome: Outcome, studies: Vec<StudyRef>) {
        if studies.is_empty() {
            return;
        }
        self.sink.emit(AuditEvent::now(EventKind::InstancesAccessed { action, outcome, actor, studies }));
    }

    /// A login to, or logout from, the admin UI, checked by the gateway.
    pub fn user_authentication(&self, user: Actor, logout: bool, outcome: Outcome) {
        let authenticator = self.gateway.clone();
        self.sink.emit(AuditEvent::now(EventKind::UserAuthentication { logout, outcome, user, authenticator }));
    }

    /// Patient records changed by `actor`: one patient, or the old and the
    /// new one of a merge or move.
    pub fn patient_record(&self, actor: Actor, action: DataAction, outcome: Outcome, patients: Vec<PatientRef>) {
        if patients.is_empty() {
            return;
        }
        self.sink.emit(AuditEvent::now(EventKind::PatientRecord { action, outcome, actor, patients }));
    }
}

/// A study as the archive index knows it, for naming in an audit record what
/// is about to change; just the UID when it is not (or no longer) indexed.
pub fn archived_study(store: &crate::archive::ArchiveStore, study_uid: &str) -> StudyRef {
    let filters = crate::archive::CfindFilters { study_instance_uid: Some(study_uid.to_string()), ..Default::default() };
    let row = store.find_studies(&filters).ok().and_then(|rows| rows.into_iter().next());
    let mut study = StudyRef::new(study_uid);
    if let Some(row) = row {
        study.patient = row.patient_id.filter(|id| !id.is_empty()).map(|id| PatientRef {
            id,
            issuer: None,
            name: row.patient_name.filter(|n| !n.is_empty()),
        });
        study.accession = row.accession_number.filter(|a| !a.is_empty());
    }
    study
}

/// The identifying attributes of an instance an audit record names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstanceIds {
    pub study_uid: String,
    pub patient: Option<PatientRef>,
    pub accession: Option<String>,
}

const SPECIFIC_CHARACTER_SET: Tag = Tag(0x0008, 0x0005);
const ACCESSION_NUMBER: Tag = Tag(0x0008, 0x0050);
const PATIENT_NAME: Tag = Tag(0x0010, 0x0010);
const PATIENT_ID: Tag = Tag(0x0010, 0x0020);
const ISSUER_OF_PATIENT_ID: Tag = Tag(0x0010, 0x0021);
const STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);

/// The tags [`InstanceIds::from_object`] reads, for a sparse read of the
/// dataset header; the character set is among them so names decode.
pub const ID_TAGS: [Tag; 6] =
    [SPECIFIC_CHARACTER_SET, ACCESSION_NUMBER, PATIENT_NAME, PATIENT_ID, ISSUER_OF_PATIENT_ID, STUDY_INSTANCE_UID];
/// Nothing [`ID_TAGS`] needs comes after this tag.
pub const ID_TAGS_END: Tag = STUDY_INSTANCE_UID;

fn text(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element_opt(tag)
        .ok()
        .flatten()
        .and_then(|e| e.to_str().ok().map(|s| s.trim_end_matches('\0').trim().to_string()))
        .filter(|s| !s.is_empty())
}

impl InstanceIds {
    /// Only the study, as a request path names it.
    pub fn study(study_uid: &str) -> Self {
        InstanceIds { study_uid: study_uid.to_string(), ..Default::default() }
    }

    pub fn from_object(obj: &InMemDicomObject) -> Self {
        InstanceIds {
            study_uid: text(obj, STUDY_INSTANCE_UID).unwrap_or_default(),
            patient: text(obj, PATIENT_ID).map(|id| PatientRef {
                id,
                issuer: text(obj, ISSUER_OF_PATIENT_ID),
                name: text(obj, PATIENT_NAME),
            }),
            accession: text(obj, ACCESSION_NUMBER),
        }
    }

    /// From a DICOM JSON dataset (PS3.18 F.2).
    pub fn from_json(value: &serde_json::Value) -> Self {
        let first = |tag: &str| {
            let v = &value[tag]["Value"][0];
            // A person name is an object; its alphabetic group is the name.
            v.as_str()
                .or_else(|| v["Alphabetic"].as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        InstanceIds {
            study_uid: first("0020000D").unwrap_or_default(),
            patient: first("00100020").map(|id| PatientRef {
                id,
                issuer: first("00100021"),
                name: first("00100010"),
            }),
            accession: first("00080050"),
        }
    }
}

/// Who takes part in the operations of one association or request: the
/// caller, the gateway, and for a relay the backend with the credential the
/// gateway presents to it when that is not the caller's own.
#[derive(Clone)]
pub struct Parties {
    sink: AuditSink,
    gateway: Actor,
    caller: Actor,
    backend: Option<Actor>,
    credential: Option<Actor>,
}

impl Parties {
    pub fn new(ctx: &AuditContext, caller: Actor, backend: Option<Actor>, credential: Option<Actor>) -> Self {
        Parties { sink: ctx.sink.clone(), gateway: ctx.gateway.clone(), caller, backend, credential }
    }

    /// The caller's leg (caller → gateway) and, for a relay, the backend leg
    /// (gateway → backend, asked for by the caller).
    fn legs(&self) -> (Leg, Option<Leg>) {
        let front = Leg {
            source: self.caller.clone(),
            destination: self.gateway.clone(),
            requestor: Requestor::Source,
            credential: None,
        };
        let back = self.backend.clone().map(|backend| Leg {
            source: self.gateway.clone(),
            destination: backend,
            requestor: Requestor::Other(self.caller.clone()),
            credential: self.credential.clone(),
        });
        (front, back)
    }

    pub fn caller(&self) -> &Actor {
        &self.caller
    }

    /// Instances coming in from the caller and, for a relay, going on.
    pub fn inbound(&self) -> TransferAudit {
        let (front, back) = self.legs();
        let scope = |leg: Leg| {
            SharedScope::new(AuditScope::new(
                &self.sink,
                ScopeTemplate::Transferred { leg: Box::new(leg), action: DataAction::Create },
            ))
        };
        TransferAudit { front: scope(front), back: back.map(scope) }
    }

    /// Instances retrieved for the caller: from a relaying backend to the
    /// gateway, and from the gateway on to `to` (a C-MOVE or SEND-RS
    /// destination) or, without one, back to the caller itself. The
    /// gateway sends on the second leg, so it also records Begin
    /// Transferring there.
    pub fn outbound(&self, to: Option<Actor>) -> TransferAudit {
        let read = |leg: Leg| ScopeTemplate::Transferred { leg: Box::new(leg), action: DataAction::Read };
        let (destination, requestor) = match to {
            Some(to) => (to, Requestor::Other(self.caller.clone())),
            None => (self.caller.clone(), Requestor::Destination),
        };
        let front = Leg { source: self.gateway.clone(), destination, requestor, credential: None };
        let back = self.backend.clone().map(|backend| Leg {
            source: backend,
            destination: self.gateway.clone(),
            requestor: Requestor::Other(self.caller.clone()),
            credential: self.credential.clone(),
        });
        TransferAudit {
            front: SharedScope::new(AuditScope::new(&self.sink, read(front)).announcing()),
            back: back.map(|leg| SharedScope::new(AuditScope::new(&self.sink, read(leg)))),
        }
    }

    /// One query, on the caller's leg and, when it went to a relaying
    /// backend, on the backend leg. `reached_backend` is false when it was
    /// refused before the backend was asked.
    pub fn query(
        &self,
        sop_class: &str,
        query: QueryPayload,
        patient: Option<PatientRef>,
        outcome: Outcome,
        reached_backend: bool,
    ) {
        let (front, back) = self.legs();
        let event = |leg| {
            AuditEvent::now(EventKind::Query {
                leg,
                outcome,
                sop_class: sop_class.to_string(),
                query: query.clone(),
                patient: patient.clone(),
            })
        };
        self.sink.emit(event(front));
        if let (Some(back), true) = (back, reached_backend) {
            self.sink.emit(event(back));
        }
    }
}

/// The audit records of one association or request that moves instances:
/// the caller's leg (`front`) and, for a relay, the backend leg (`back`).
#[derive(Clone)]
pub struct TransferAudit {
    front: SharedScope,
    back: Option<SharedScope>,
}

impl TransferAudit {
    /// Count one instance with its outcome on each leg; `None` leaves it
    /// off that leg, as for an instance refused before the backend was asked.
    pub fn add(&self, ids: &InstanceIds, sop_class: &str, front: Option<bool>, back: Option<bool>) {
        if ids.study_uid.is_empty() {
            // Nothing to name the record by; the log has the failure.
            return;
        }
        let accession = ids.accession.as_deref();
        if let Some(ok) = front {
            self.front.add(&ids.study_uid, sop_class, ids.patient.as_ref(), accession, ok);
        }
        if let (Some(scope), Some(ok)) = (&self.back, back) {
            scope.add(&ids.study_uid, sop_class, ids.patient.as_ref(), accession, ok);
        }
    }

    /// The operation ended normally. Records are emitted once every clone
    /// is gone.
    pub fn complete(&self) {
        self.front.mark_complete();
        if let Some(back) = &self.back {
            back.mark_complete();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::event::{AuditEvent, EventKind, Outcome};
    use dicom_core::{DataElement, PrimitiveValue, VR};

    fn ctx() -> (AuditContext, tokio::sync::mpsc::Receiver<AuditEvent>) {
        let (sink, rx) = AuditSink::channel(16);
        (AuditContext::new(sink, Actor::dicom_node("GW", None, None)), rx)
    }

    fn drain(rx: &mut tokio::sync::mpsc::Receiver<AuditEvent>) -> Vec<AuditEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn ids(study: &str) -> InstanceIds {
        InstanceIds {
            study_uid: study.into(),
            patient: Some(PatientRef { id: "P1".into(), issuer: None, name: None }),
            accession: Some("A1".into()),
        }
    }

    #[test]
    fn relay_records_both_legs_with_the_same_requestor() {
        let (ctx, mut rx) = ctx();
        let caller = Actor::dicom_node("CT01", Some("10.0.0.5".into()), None);
        let backend = Actor::dicom_node("PACS", Some("10.0.0.9".into()), None);
        let fallback = Actor { user_id: "fallback-token".into(), ae_title: None, user_name: None, address: None };
        let audit = Parties::new(&ctx, caller.clone(), Some(backend.clone()), Some(fallback.clone())).inbound();
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(true), Some(true));
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(false), None);
        audit.complete();
        drop(audit);

        let events = drain(&mut rx);
        assert_eq!(events.len(), 2);
        let legs: Vec<(&Leg, Outcome, u32)> = events
            .iter()
            .map(|e| match &e.kind {
                EventKind::InstancesTransferred { leg, outcome, studies, .. } => {
                    (leg, *outcome, studies[0].sop_classes.values().sum())
                }
                other => panic!("{other:?}"),
            })
            .collect();
        // Caller's leg: one stored, one failed before the backend.
        assert_eq!(legs[0].0.source, caller);
        assert_eq!((legs[0].1, legs[0].2), (Outcome::MinorFailure, 1));
        // Backend leg: only what reached the backend.
        assert_eq!(legs[1].0.destination, backend);
        assert_eq!(legs[1].0.requestor, Requestor::Other(caller));
        assert_eq!(legs[1].0.credential, Some(fallback));
        assert_eq!((legs[1].1, legs[1].2), (Outcome::Success, 1));
    }

    #[test]
    fn archive_records_the_callers_leg_only() {
        let (ctx, mut rx) = ctx();
        let audit = Parties::new(&ctx, Actor::dicom_node("CT01", None, None), None, None).inbound();
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(true), Some(true));
        audit.complete();
        drop(audit);
        assert_eq!(drain(&mut rx).len(), 1);
    }

    #[test]
    fn query_is_recorded_on_each_leg_it_reached() {
        let (ctx, mut rx) = ctx();
        let caller = Actor::dicom_node("CT01", None, None);
        let backend = Actor::dicom_node("PACS", None, None);
        let parties = Parties::new(&ctx, caller.clone(), Some(backend.clone()), None);
        let payload = QueryPayload { bytes: b"PatientID=P1".to_vec(), transfer_syntax: None };
        parties.query(QUERY_SOP_CLASS, payload.clone(), None, Outcome::Success, true);
        parties.query(QUERY_SOP_CLASS, payload, None, Outcome::SeriousFailure, false);

        let legs: Vec<(Leg, Outcome)> = drain(&mut rx)
            .into_iter()
            .map(|e| match e.kind {
                EventKind::Query { leg, outcome, .. } => (leg, outcome),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(legs.len(), 3, "the refused query never reached the backend");
        assert_eq!(legs[0].0.source, caller);
        assert_eq!(legs[1].0.destination, backend);
        assert_eq!(legs[1].0.requestor, Requestor::Other(caller.clone()));
        assert_eq!((legs[2].0.source.clone(), legs[2].1), (caller, Outcome::SeriousFailure));
    }

    #[test]
    fn instance_without_study_is_skipped() {
        let (ctx, mut rx) = ctx();
        let audit = Parties::new(&ctx, Actor::dicom_node("CT01", None, None), None, None).inbound();
        audit.add(&InstanceIds::default(), "1.2", Some(false), None);
        audit.complete();
        drop(audit);
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn move_records_backend_and_destination_legs() {
        let (ctx, mut rx) = ctx();
        let caller = Actor::dicom_node("WS01", None, None);
        let backend = Actor::dicom_node("PACS", None, None);
        let dest = Actor::dicom_node("VIEWER", None, None);
        let audit = Parties::new(&ctx, caller.clone(), Some(backend.clone()), None).outbound(Some(dest.clone()));
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(true), Some(true));
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(false), Some(true));
        audit.complete();
        drop(audit);

        let events = drain(&mut rx);
        assert_eq!(events.len(), 3, "begin, then one record per leg");
        let EventKind::BeginTransferring { leg, .. } = &events[0].kind else { panic!("{:?}", events[0].kind) };
        assert_eq!((&leg.source, &leg.destination), (&ctx.gateway, &dest));
        let EventKind::InstancesTransferred { leg, action, outcome, .. } = &events[1].kind else { panic!() };
        assert_eq!((&leg.destination, *action, *outcome), (&dest, DataAction::Read, Outcome::MinorFailure));
        assert_eq!(leg.requestor, Requestor::Other(caller.clone()));
        let EventKind::InstancesTransferred { leg, outcome, .. } = &events[2].kind else { panic!() };
        assert_eq!((&leg.source, *outcome), (&backend, Outcome::Success), "both were retrieved");
    }

    #[test]
    fn get_sends_back_to_the_caller() {
        let (ctx, mut rx) = ctx();
        let caller = Actor::dicom_node("WS01", None, None);
        let audit = Parties::new(&ctx, caller.clone(), None, None).outbound(None);
        audit.add(&ids("1.2.3"), "1.2.840.10008.5.1.4.1.1.2", Some(true), Some(true));
        audit.complete();
        drop(audit);
        let events = drain(&mut rx);
        let EventKind::InstancesTransferred { leg, .. } = &events[1].kind else { panic!("{:?}", events[1].kind) };
        assert_eq!((&leg.destination, &leg.requestor), (&caller, &Requestor::Destination));
    }

    #[test]
    fn alerts_are_held_back_per_peer_and_counted_into_the_next() {
        let limiter = AlertLimiter::default();
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let kind = AlertKind::NodeAuthentication;
        assert_eq!(limiter.admit(kind, "10.0.0.1", at(0)), Some(0));
        assert_eq!(limiter.admit(kind, "10.0.0.1", at(1)), None);
        assert_eq!(limiter.admit(kind, "10.0.0.1", at(30)), None);
        assert_eq!(limiter.admit(kind, "10.0.0.2", at(30)), Some(0), "another peer");
        assert_eq!(limiter.admit(AlertKind::UseOfRestrictedFunction, "10.0.0.1", at(30)), Some(0), "another kind");
        assert_eq!(limiter.admit(kind, "10.0.0.1", at(61)), Some(2), "the two held back are counted");
        assert_eq!(limiter.admit(kind, "10.0.0.1", at(62)), None);
    }

    #[test]
    fn peer_alert_reports_what_was_held_back() {
        let (ctx, mut rx) = ctx();
        let peer = Actor::http_client("10.0.0.1".into(), None);
        ctx.peer_alert(AlertKind::NodeAuthentication, "10.0.0.1", peer.clone(), "refused".into());
        ctx.peer_alert(AlertKind::NodeAuthentication, "10.0.0.1", peer, "refused".into());
        let events = drain(&mut rx);
        assert_eq!(events.len(), 1);
        let EventKind::SecurityAlert { subject, outcome, .. } = &events[0].kind else { panic!() };
        assert_eq!((subject, *outcome), (&AlertSubject::Node("10.0.0.1".into()), Outcome::MinorFailure));
    }

    #[test]
    fn url_node_takes_the_host_as_address() {
        let node = url_node("https://pacs.example.org:8443/dicomweb");
        assert_eq!(node.user_id, "https://pacs.example.org:8443/dicomweb");
        assert_eq!(node.address.as_deref(), Some("pacs.example.org"));
    }

    #[test]
    fn ids_from_object_and_json() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3\0")));
        obj.put(DataElement::new(PATIENT_ID, VR::LO, PrimitiveValue::from("P1 ")));
        obj.put(DataElement::new(ISSUER_OF_PATIENT_ID, VR::LO, PrimitiveValue::from("HOSP")));
        obj.put(DataElement::new(PATIENT_NAME, VR::PN, PrimitiveValue::from("Doe^Jane")));
        let from_obj = InstanceIds::from_object(&obj);
        assert_eq!(from_obj.study_uid, "1.2.3");
        assert_eq!(from_obj.patient, Some(PatientRef { id: "P1".into(), issuer: Some("HOSP".into()), name: Some("Doe^Jane".into()) }));
        assert_eq!(from_obj.accession, None);

        let json = serde_json::json!({
            "0020000D": {"vr": "UI", "Value": ["1.2.3"]},
            "00100020": {"vr": "LO", "Value": ["P1"]},
            "00100021": {"vr": "LO", "Value": ["HOSP"]},
            "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Doe^Jane"}]},
            "00080050": {"vr": "SH", "Value": ["A1"]}
        });
        let from_json = InstanceIds::from_json(&json);
        assert_eq!(from_json.patient, from_obj.patient);
        assert_eq!(from_json.accession.as_deref(), Some("A1"));
    }
}
