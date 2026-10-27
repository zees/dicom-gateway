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
//! DICOM audit messages (PS3.15 A.5) and their syslog framing.
//!
//! [`to_xml`] writes the `AuditMessage` element by hand: the schema is small
//! and fixed, and a writer with explicit escaping is all it needs.
//! [`syslog_message`] wraps the XML in an RFC 5424 message with MSGID
//! `IHE+RFC-3881`; [`octet_counted`] adds the RFC 5425 frame for TLS.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Utc};

use super::event::{
    Actor, AlertKind, AlertSubject, AppAction, AuditEvent, DataAction, EventKind, Leg, Outcome,
    PatientRef, Requestor, StudyRef,
};

/// `AuditSourceIdentification` of every message this gateway sends.
#[derive(Debug, Clone)]
pub struct SourceIdentity {
    pub audit_source_id: String,
    pub enterprise_site_id: Option<String>,
}

/// A coded value: `csd-code`, `codeSystemName`, `originalText`.
#[derive(Clone, Copy)]
struct Code(&'static str, &'static str, &'static str);

const DCM: &str = "DCM";
const RFC3881: &str = "RFC-3881";

// Event IDs.
const EV_APPLICATION_ACTIVITY: Code = Code("110100", DCM, "Application Activity");
const EV_AUDIT_LOG_USED: Code = Code("110101", DCM, "Audit Log Used");
const EV_BEGIN_TRANSFERRING: Code = Code("110102", DCM, "Begin Transferring DICOM Instances");
const EV_INSTANCES_ACCESSED: Code = Code("110103", DCM, "DICOM Instances Accessed");
const EV_INSTANCES_TRANSFERRED: Code = Code("110104", DCM, "DICOM Instances Transferred");
const EV_PATIENT_RECORD: Code = Code("110110", DCM, "Patient Record");
const EV_QUERY: Code = Code("110112", DCM, "Query");
const EV_SECURITY_ALERT: Code = Code("110113", DCM, "Security Alert");
const EV_USER_AUTHENTICATION: Code = Code("110114", DCM, "User Authentication");

// Event type codes.
const TY_APPLICATION_START: Code = Code("110120", DCM, "Application Start");
const TY_APPLICATION_STOP: Code = Code("110121", DCM, "Application Stop");
const TY_LOGIN: Code = Code("110122", DCM, "Login");
const TY_LOGOUT: Code = Code("110123", DCM, "Logout");

// Active participant roles.
const ROLE_APPLICATION: Code = Code("110150", DCM, "Application");
const ROLE_LAUNCHER: Code = Code("110151", DCM, "Application Launcher");
const ROLE_DESTINATION: Code = Code("110152", DCM, "Destination Role ID");
const ROLE_SOURCE: Code = Code("110153", DCM, "Source Role ID");

// Participant object ID types.
const ID_PATIENT: Code = Code("2", RFC3881, "Patient Number");
const ID_URI: Code = Code("12", RFC3881, "URI");
const ID_STUDY: Code = Code("110180", DCM, "Study Instance UID");
const ID_SOP_CLASS: Code = Code("110181", DCM, "SOP Class UID");
const ID_NODE: Code = Code("110182", DCM, "Node ID");

/// `AuditSourceTypeCode` 4: application server process tier.
const SOURCE_TYPE_APP_SERVER: Code = Code("4", DCM, "Application Server");

impl AlertKind {
    fn code(self) -> Code {
        match self {
            AlertKind::NodeAuthentication => Code("110126", DCM, "Node Authentication"),
            AlertKind::NetworkConfiguration => Code("110128", DCM, "Network Configuration"),
            AlertKind::SecurityConfiguration => Code("110129", DCM, "Security Configuration"),
            AlertKind::SoftwareConfiguration => Code("110131", DCM, "Software Configuration"),
            AlertKind::UseOfRestrictedFunction => Code("110132", DCM, "Use of Restricted Function"),
            AlertKind::AuditRecordingStopped => Code("110133", DCM, "Audit Recording Stopped"),
            AlertKind::AuditRecordingStarted => Code("110134", DCM, "Audit Recording Started"),
        }
    }
}

// ── XML ───────────────────────────────────────────────────────────────────────

/// Escape for an attribute value or element text. Characters XML 1.0 does
/// not allow at all become U+FFFD; tab and line breaks are kept as character
/// references so attribute normalisation does not turn them into spaces.
fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\u{0}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    out
}

/// RFC 3339 UTC with milliseconds, as both `xs:dateTime` and the RFC 5424
/// TIMESTAMP accept it.
fn timestamp(t: &DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

struct Xml(String);

impl Xml {
    fn code(&mut self, element: &str, c: Code) {
        let _ = write!(
            self.0,
            r#"<{element} csd-code="{}" codeSystemName="{}" originalText="{}"/>"#,
            c.0, c.1, c.2
        );
    }

    fn participant(&mut self, actor: &Actor, requestor: bool, role: Option<Code>) {
        let _ = write!(self.0, r#"<ActiveParticipant UserID="{}""#, escape(&actor.user_id));
        if let Some(ae) = &actor.ae_title {
            let _ = write!(self.0, r#" AlternativeUserID="AETITLES={}""#, escape(ae));
        }
        if let Some(name) = &actor.user_name {
            let _ = write!(self.0, r#" UserName="{}""#, escape(name));
        }
        let _ = write!(self.0, r#" UserIsRequestor="{requestor}""#);
        if let Some(addr) = &actor.address {
            // Type 2 is an IP address, 1 a machine name.
            let kind = if addr.parse::<std::net::IpAddr>().is_ok() { 2 } else { 1 };
            let _ = write!(
                self.0,
                r#" NetworkAccessPointID="{}" NetworkAccessPointTypeCode="{kind}""#,
                escape(addr)
            );
        }
        match role {
            Some(role) => {
                self.0.push('>');
                self.code("RoleIDCode", role);
                self.0.push_str("</ActiveParticipant>");
            }
            None => self.0.push_str("/>"),
        }
    }

    fn leg(&mut self, leg: &Leg) {
        self.participant(&leg.source, leg.requestor == Requestor::Source, Some(ROLE_SOURCE));
        self.participant(&leg.destination, leg.requestor == Requestor::Destination, Some(ROLE_DESTINATION));
        if let Requestor::Other(actor) = &leg.requestor {
            self.participant(actor, true, None);
        }
        if let Some(credential) = &leg.credential {
            self.participant(credential, false, None);
        }
    }

    fn object_open(&mut self, id: &str, type_code: u8, role: u8, id_type: Code) {
        let _ = write!(
            self.0,
            r#"<ParticipantObjectIdentification ParticipantObjectID="{}" ParticipantObjectTypeCode="{type_code}" ParticipantObjectTypeCodeRole="{role}">"#,
            escape(id)
        );
        self.code("ParticipantObjectIDTypeCode", id_type);
    }

    fn detail(&mut self, kind: &str, value: &[u8]) {
        let _ = write!(
            self.0,
            r#"<ParticipantObjectDetail type="{}" value="{}"/>"#,
            escape(kind),
            BASE64.encode(value)
        );
    }

    fn object_close(&mut self) {
        self.0.push_str("</ParticipantObjectIdentification>");
    }

    fn patient(&mut self, p: &PatientRef) {
        // HL7 CX: ID^^^Authority, with an OID authority as &OID&ISO.
        let id = match p.issuer.as_deref().filter(|i| !i.is_empty()) {
            Some(oid) if is_oid(oid) => format!("{}^^^&{oid}&ISO", p.id),
            Some(issuer) => format!("{}^^^{issuer}", p.id),
            None => p.id.clone(),
        };
        // Type 1 person, role 1 patient.
        self.object_open(&id, 1, 1, ID_PATIENT);
        if let Some(name) = p.name.as_deref().filter(|n| !n.is_empty()) {
            let _ = write!(self.0, "<ParticipantObjectName>{}</ParticipantObjectName>", escape(name));
        }
        self.object_close();
    }

    fn study(&mut self, s: &StudyRef) {
        // Type 2 system object, role 3 report.
        self.object_open(&s.study_uid, 2, 3, ID_STUDY);
        for (uid, count) in &s.sop_classes {
            let _ = write!(self.0, r#"<SOPClass UID="{}" NumberOfInstances="{count}"/>"#, escape(uid));
        }
        if let Some(acc) = &s.accession {
            let _ = write!(self.0, r#"<Accession Number="{}"/>"#, escape(acc));
        }
        self.object_close();
    }

    /// Studies, then each distinct patient once.
    fn studies_and_patients(&mut self, studies: &[StudyRef]) {
        for s in studies {
            self.study(s);
        }
        let mut patients: Vec<&PatientRef> = studies.iter().filter_map(|s| s.patient.as_ref()).collect();
        patients.sort();
        patients.dedup();
        for p in patients {
            self.patient(p);
        }
    }
}

fn is_oid(s: &str) -> bool {
    s.contains('.') && s.split('.').all(|arc| !arc.is_empty() && arc.bytes().all(|b| b.is_ascii_digit()))
}

/// The `AuditMessage` document for `event`.
pub fn to_xml(event: &AuditEvent, source: &SourceIdentity) -> String {
    let (id, action, outcome, type_code) = match &event.kind {
        EventKind::ApplicationActivity { action, .. } => (
            EV_APPLICATION_ACTIVITY,
            'E',
            Outcome::Success,
            Some(match action {
                AppAction::Start => TY_APPLICATION_START,
                AppAction::Stop => TY_APPLICATION_STOP,
            }),
        ),
        EventKind::SecurityAlert { kind, outcome, .. } => (EV_SECURITY_ALERT, 'E', *outcome, Some(kind.code())),
        EventKind::UserAuthentication { logout, outcome, .. } => {
            (EV_USER_AUTHENTICATION, 'E', *outcome, Some(if *logout { TY_LOGOUT } else { TY_LOGIN }))
        }
        EventKind::Query { outcome, .. } => (EV_QUERY, 'E', *outcome, None),
        EventKind::BeginTransferring { .. } => (EV_BEGIN_TRANSFERRING, 'E', Outcome::Success, None),
        EventKind::InstancesTransferred { action, outcome, .. } => {
            (EV_INSTANCES_TRANSFERRED, action.code(), *outcome, None)
        }
        EventKind::InstancesAccessed { action, outcome, .. } => {
            (EV_INSTANCES_ACCESSED, action.code(), *outcome, None)
        }
        EventKind::PatientRecord { action, outcome, .. } => (EV_PATIENT_RECORD, action.code(), *outcome, None),
        EventKind::AuditLogUsed { outcome, .. } => (EV_AUDIT_LOG_USED, DataAction::Read.code(), *outcome, None),
    };

    let mut x = Xml(String::with_capacity(1024));
    x.0.push_str(r#"<?xml version="1.0" encoding="UTF-8"?><AuditMessage>"#);
    let _ = write!(
        x.0,
        r#"<EventIdentification EventActionCode="{action}" EventDateTime="{}" EventOutcomeIndicator="{}">"#,
        timestamp(&event.time),
        outcome.code()
    );
    x.code("EventID", id);
    if let Some(t) = type_code {
        x.code("EventTypeCode", t);
    }
    x.0.push_str("</EventIdentification>");

    match &event.kind {
        EventKind::ApplicationActivity { application, launcher, .. } => {
            x.participant(application, false, Some(ROLE_APPLICATION));
            if let Some(l) = launcher {
                x.participant(l, true, Some(ROLE_LAUNCHER));
            }
        }
        EventKind::SecurityAlert { reporter, performer, .. } => {
            x.participant(reporter, true, None);
            if let Some(p) = performer {
                x.participant(p, false, None);
            }
        }
        EventKind::UserAuthentication { user, authenticator, .. } => {
            x.participant(user, true, None);
            x.participant(authenticator, false, None);
        }
        EventKind::Query { leg, .. }
        | EventKind::BeginTransferring { leg, .. }
        | EventKind::InstancesTransferred { leg, .. } => x.leg(leg),
        EventKind::InstancesAccessed { actor, .. } | EventKind::PatientRecord { actor, .. } => {
            x.participant(actor, true, None);
        }
        EventKind::AuditLogUsed { user, .. } => x.participant(user, true, None),
    }

    let _ = write!(x.0, r#"<AuditSourceIdentification AuditSourceID="{}""#, escape(&source.audit_source_id));
    if let Some(site) = &source.enterprise_site_id {
        let _ = write!(x.0, r#" AuditEnterpriseSiteID="{}""#, escape(site));
    }
    x.0.push('>');
    x.code("AuditSourceTypeCode", SOURCE_TYPE_APP_SERVER);
    x.0.push_str("</AuditSourceIdentification>");

    match &event.kind {
        EventKind::ApplicationActivity { .. } | EventKind::UserAuthentication { .. } => {}
        EventKind::SecurityAlert { subject, detail, .. } => {
            let (id, id_type) = match subject {
                AlertSubject::Node(addr) => (addr.as_str(), ID_NODE),
                AlertSubject::Uri(uri) => (uri.as_str(), ID_URI),
            };
            // Type 2 system object, role 13 security resource.
            x.object_open(id, 2, 13, id_type);
            x.detail("Alert Description", detail.as_bytes());
            x.object_close();
        }
        EventKind::Query { sop_class, query, patient, .. } => {
            // Type 2 system object, role 3 report.
            x.object_open(sop_class, 2, 3, ID_SOP_CLASS);
            let _ = write!(x.0, "<ParticipantObjectQuery>{}</ParticipantObjectQuery>", BASE64.encode(&query.bytes));
            if let Some(ts) = &query.transfer_syntax {
                x.detail("TransferSyntax", ts.as_bytes());
            }
            x.object_close();
            if let Some(p) = patient {
                x.patient(p);
            }
        }
        EventKind::BeginTransferring { studies, .. }
        | EventKind::InstancesTransferred { studies, .. }
        | EventKind::InstancesAccessed { studies, .. } => x.studies_and_patients(studies),
        EventKind::PatientRecord { patients, .. } => {
            for p in patients {
                x.patient(p);
            }
        }
        EventKind::AuditLogUsed { log_uri, .. } => {
            // Type 2 system object, role 13 security resource.
            x.object_open(log_uri, 2, 13, ID_URI);
            x.object_close();
        }
    }

    x.0.push_str("</AuditMessage>");
    x.0
}

// ── Syslog ────────────────────────────────────────────────────────────────────

/// Facility 10 (authpriv) × 8 + severity 5 (notice).
const PRI: u8 = 85;
const MSGID: &str = "IHE+RFC-3881";
const BOM: &str = "\u{FEFF}";

/// An RFC 5424 header field: printable US-ASCII without spaces, at most
/// `max` characters, `-` when empty.
fn header_field(s: &str, max: usize) -> String {
    let field: String = s
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { '_' })
        .take(max)
        .collect();
    if field.is_empty() { "-".to_string() } else { field }
}

/// Process-level fields of every syslog message.
#[derive(Debug, Clone)]
pub struct SyslogHeader {
    pub hostname: String,
    pub app_name: String,
    pub proc_id: String,
}

/// RFC 5424 message carrying `xml`; its TIMESTAMP is the event time.
pub fn syslog_message(header: &SyslogHeader, time: &DateTime<Utc>, xml: &str) -> Vec<u8> {
    format!(
        "<{PRI}>1 {} {} {} {} {MSGID} - {BOM}{xml}",
        timestamp(time),
        header_field(&header.hostname, 255),
        header_field(&header.app_name, 48),
        header_field(&header.proc_id, 128),
    )
    .into_bytes()
}

/// RFC 5425 octet-counting frame: the length in bytes, a space, the message.
// Used by the syslog-over-TLS sender (plan 43 step 4).
#[allow(dead_code)]
pub fn octet_counted(message: &[u8]) -> Vec<u8> {
    let mut out = format!("{} ", message.len()).into_bytes();
    out.extend_from_slice(message);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::event::{QueryPayload, StudyRef};
    use chrono::TimeZone;

    fn time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 27, 14, 3, 7).unwrap() + chrono::Duration::milliseconds(42)
    }

    fn source() -> SourceIdentity {
        SourceIdentity { audit_source_id: "GATEWAY01".into(), enterprise_site_id: Some("Example Hospital".into()) }
    }

    fn at(kind: EventKind) -> AuditEvent {
        AuditEvent { time: time(), kind }
    }

    fn gateway() -> Actor {
        Actor::dicom_node("GATEWAY", Some("10.0.0.1".into()), None)
    }

    fn modality() -> Actor {
        Actor::dicom_node("CT01", Some("10.0.0.5".into()), None)
    }

    const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?><AuditMessage>"#;
    const SOURCE: &str = concat!(
        r#"<AuditSourceIdentification AuditSourceID="GATEWAY01" AuditEnterpriseSiteID="Example Hospital">"#,
        r#"<AuditSourceTypeCode csd-code="4" codeSystemName="DCM" originalText="Application Server"/>"#,
        r#"</AuditSourceIdentification>"#
    );

    #[test]
    fn application_start() {
        let xml = to_xml(
            &at(EventKind::ApplicationActivity {
                action: AppAction::Start,
                application: Actor { user_id: "dicom-gateway".into(), ae_title: Some("GATEWAY".into()), user_name: None, address: None },
                launcher: None,
            }),
            &source(),
        );
        let expected = [
            HEAD,
            r#"<EventIdentification EventActionCode="E" EventDateTime="2026-10-27T14:03:07.042Z" EventOutcomeIndicator="0">"#,
            r#"<EventID csd-code="110100" codeSystemName="DCM" originalText="Application Activity"/>"#,
            r#"<EventTypeCode csd-code="110120" codeSystemName="DCM" originalText="Application Start"/>"#,
            r#"</EventIdentification>"#,
            r#"<ActiveParticipant UserID="dicom-gateway" AlternativeUserID="AETITLES=GATEWAY" UserIsRequestor="false">"#,
            r#"<RoleIDCode csd-code="110150" codeSystemName="DCM" originalText="Application"/>"#,
            r#"</ActiveParticipant>"#,
            SOURCE,
            r#"</AuditMessage>"#,
        ]
        .concat();
        assert_eq!(xml, expected);
    }

    #[test]
    fn instances_transferred() {
        let mut study = StudyRef::new("1.2.3.4");
        study.accession = Some("ACC1".into());
        study.patient = Some(PatientRef { id: "P1".into(), issuer: Some("1.2.40.0.10.1".into()), name: Some("Doe^Jane".into()) });
        study.sop_classes.insert("1.2.840.10008.5.1.4.1.1.2".into(), 12);
        let xml = to_xml(
            &at(EventKind::InstancesTransferred {
                leg: Leg { source: modality(), destination: gateway(), requestor: Requestor::Source, credential: None },
                action: DataAction::Create,
                outcome: Outcome::Success,
                studies: vec![study],
            }),
            &source(),
        );
        let expected = [
            HEAD,
            r#"<EventIdentification EventActionCode="C" EventDateTime="2026-10-27T14:03:07.042Z" EventOutcomeIndicator="0">"#,
            r#"<EventID csd-code="110104" codeSystemName="DCM" originalText="DICOM Instances Transferred"/>"#,
            r#"</EventIdentification>"#,
            r#"<ActiveParticipant UserID="CT01" AlternativeUserID="AETITLES=CT01" UserIsRequestor="true" NetworkAccessPointID="10.0.0.5" NetworkAccessPointTypeCode="2">"#,
            r#"<RoleIDCode csd-code="110153" codeSystemName="DCM" originalText="Source Role ID"/>"#,
            r#"</ActiveParticipant>"#,
            r#"<ActiveParticipant UserID="GATEWAY" AlternativeUserID="AETITLES=GATEWAY" UserIsRequestor="false" NetworkAccessPointID="10.0.0.1" NetworkAccessPointTypeCode="2">"#,
            r#"<RoleIDCode csd-code="110152" codeSystemName="DCM" originalText="Destination Role ID"/>"#,
            r#"</ActiveParticipant>"#,
            SOURCE,
            r#"<ParticipantObjectIdentification ParticipantObjectID="1.2.3.4" ParticipantObjectTypeCode="2" ParticipantObjectTypeCodeRole="3">"#,
            r#"<ParticipantObjectIDTypeCode csd-code="110180" codeSystemName="DCM" originalText="Study Instance UID"/>"#,
            r#"<SOPClass UID="1.2.840.10008.5.1.4.1.1.2" NumberOfInstances="12"/>"#,
            r#"<Accession Number="ACC1"/>"#,
            r#"</ParticipantObjectIdentification>"#,
            r#"<ParticipantObjectIdentification ParticipantObjectID="P1^^^&amp;1.2.40.0.10.1&amp;ISO" ParticipantObjectTypeCode="1" ParticipantObjectTypeCodeRole="1">"#,
            r#"<ParticipantObjectIDTypeCode csd-code="2" codeSystemName="RFC-3881" originalText="Patient Number"/>"#,
            r#"<ParticipantObjectName>Doe^Jane</ParticipantObjectName>"#,
            r#"</ParticipantObjectIdentification>"#,
            r#"</AuditMessage>"#,
        ]
        .concat();
        assert_eq!(xml, expected);
    }

    #[test]
    fn relayed_leg_lists_requestor_and_credential() {
        let backend = Actor::http_client("pacs.example.org".into(), None);
        let credential = Actor { user_id: "fallback-token".into(), ae_title: None, user_name: None, address: None };
        let xml = to_xml(
            &at(EventKind::BeginTransferring {
                leg: Leg { source: gateway(), destination: backend, requestor: Requestor::Other(modality()), credential: Some(credential) },
                studies: vec![StudyRef::new("1.2.3")],
            }),
            &source(),
        );
        assert!(xml.contains(r#"NetworkAccessPointID="pacs.example.org" NetworkAccessPointTypeCode="1""#), "{xml}");
        assert!(xml.contains(r#"<ActiveParticipant UserID="CT01" AlternativeUserID="AETITLES=CT01" UserIsRequestor="true" NetworkAccessPointID="10.0.0.5" NetworkAccessPointTypeCode="2"/>"#), "{xml}");
        assert!(xml.contains(r#"<ActiveParticipant UserID="fallback-token" UserIsRequestor="false"/>"#), "{xml}");
        assert_eq!(xml.matches(r#"UserIsRequestor="true""#).count(), 1);
    }

    #[test]
    fn query_carries_base64_query_and_transfer_syntax() {
        let xml = to_xml(
            &at(EventKind::Query {
                leg: Leg { source: modality(), destination: gateway(), requestor: Requestor::Source, credential: None },
                outcome: Outcome::Success,
                sop_class: "1.2.840.10008.5.1.4.1.2.2.1".into(),
                query: QueryPayload { bytes: b"PatientID=P1".to_vec(), transfer_syntax: Some("1.2.840.10008.1.2.1".into()) },
                patient: None,
            }),
            &source(),
        );
        assert!(xml.contains("<ParticipantObjectQuery>UGF0aWVudElEPVAx</ParticipantObjectQuery>"), "{xml}");
        assert!(xml.contains(r#"<ParticipantObjectDetail type="TransferSyntax" value="MS4yLjg0MC4xMDAwOC4xLjIuMQ=="/>"#), "{xml}");
        assert!(xml.contains(r#"originalText="SOP Class UID""#));
    }

    #[test]
    fn security_alert_for_node_authentication() {
        let xml = to_xml(
            &at(EventKind::SecurityAlert {
                kind: AlertKind::NodeAuthentication,
                outcome: Outcome::MinorFailure,
                reporter: gateway(),
                performer: Some(Actor::http_client("10.9.9.9".into(), None)),
                subject: AlertSubject::Node("10.9.9.9".into()),
                detail: "no client certificate".into(),
            }),
            &source(),
        );
        assert!(xml.contains(r#"EventOutcomeIndicator="4""#));
        assert!(xml.contains(r#"<EventTypeCode csd-code="110126" codeSystemName="DCM" originalText="Node Authentication"/>"#));
        assert!(xml.contains(r#"ParticipantObjectTypeCodeRole="13""#));
        assert!(xml.contains(r#"originalText="Node ID""#));
    }

    #[test]
    fn patient_merge_lists_both_patients() {
        let xml = to_xml(
            &at(EventKind::PatientRecord {
                action: DataAction::Update,
                outcome: Outcome::Success,
                actor: Actor::person("admin", Some("127.0.0.1".into())),
                patients: vec![
                    PatientRef { id: "OLD".into(), issuer: Some("HOSP".into()), name: None },
                    PatientRef { id: "NEW".into(), issuer: Some("HOSP".into()), name: None },
                ],
            }),
            &source(),
        );
        assert!(xml.contains(r#"EventActionCode="U""#));
        assert!(xml.contains(r#"ParticipantObjectID="OLD^^^HOSP""#));
        assert!(xml.contains(r#"ParticipantObjectID="NEW^^^HOSP""#));
    }

    #[test]
    fn escapes_markup_and_control_characters() {
        assert_eq!(escape(r#"a<b>&"c'"#), "a&lt;b&gt;&amp;&quot;c&apos;");
        assert_eq!(escape("x\ty\nz"), "x&#9;y&#10;z");
        assert_eq!(escape("\u{1B}$B"), "\u{FFFD}$B");
        assert_eq!(escape("Müller^Jürgen"), "Müller^Jürgen");
    }

    #[test]
    fn oid_detection() {
        assert!(is_oid("1.2.40.0.10.1"));
        assert!(!is_oid("HOSP"));
        assert!(!is_oid("1..2"));
        assert!(!is_oid("12"));
    }

    #[test]
    fn syslog_frame() {
        let header = SyslogHeader { hostname: "gw host".into(), app_name: "dicom-gateway".into(), proc_id: "".into() };
        let msg = syslog_message(&header, &time(), "<AuditMessage/>");
        let text = String::from_utf8(msg.clone()).unwrap();
        assert_eq!(
            text,
            "<85>1 2026-10-27T14:03:07.042Z gw_host dicom-gateway - IHE+RFC-3881 - \u{FEFF}<AuditMessage/>"
        );
        let framed = octet_counted(&msg);
        let prefix = format!("{} ", msg.len());
        assert!(framed.starts_with(prefix.as_bytes()));
        assert_eq!(&framed[prefix.len()..], &msg[..]);
    }

    #[test]
    fn octet_count_is_bytes_not_chars() {
        // "ü" is two bytes in UTF-8.
        assert_eq!(octet_counted("ü".as_bytes()), b"2 \xC3\xBC".to_vec());
    }

    #[test]
    fn header_fields_are_truncated() {
        assert_eq!(header_field(&"a".repeat(60), 48).len(), 48);
        assert_eq!(header_field("", 48), "-");
    }
}
