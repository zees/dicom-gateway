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
//! Raw audit messages into searchable fields (plan 44 A2).
//!
//! The raw bytes are the record; what is parsed here only serves search and
//! display. Parsing never fails: a message that is not RFC 5424, or whose
//! XML is broken, comes back with `parse_error` set and as many fields as
//! could be read, and is stored all the same, as ATNA requires.
//!
//! Both the DICOM schema (`csd-code`) and the older RFC 3881 one (`code`)
//! name the code attribute; either is accepted.

use chrono::{DateTime, NaiveDateTime};
use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;

/// What the message turned out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    DicomXml,
    /// Reserved for the FHIR feed (plan 44 part C).
    #[allow(dead_code)]
    FhirJson,
    /// Anything else, including syslog that is not an audit message.
    Other,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::DicomXml => "dicom-xml",
            Format::FhirJson => "fhir-json",
            Format::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Participant {
    pub user_id: Option<String>,
    pub alt_user_id: Option<String>,
    pub user_name: Option<String>,
    pub is_requestor: Option<bool>,
    /// `code^system` of the first RoleIDCode.
    pub role: Option<String>,
    pub net_access_point: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Object {
    pub type_code: Option<i64>,
    pub role: Option<i64>,
    /// `code^system` of ParticipantObjectIDTypeCode.
    pub id_type: Option<String>,
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub format: Format,
    /// Milliseconds since the epoch.
    pub event_time: Option<i64>,
    pub event_id: Option<String>,
    pub event_types: Vec<String>,
    pub action: Option<String>,
    pub outcome: Option<i64>,
    pub source_id: Option<String>,
    pub site_id: Option<String>,
    pub participants: Vec<Participant>,
    pub objects: Vec<Object>,
    pub parse_error: Option<String>,
}

impl Parsed {
    fn empty(format: Format) -> Self {
        Parsed {
            format,
            event_time: None,
            event_id: None,
            event_types: Vec::new(),
            action: None,
            outcome: None,
            source_id: None,
            site_id: None,
            participants: Vec::new(),
            objects: Vec::new(),
            parse_error: None,
        }
    }
}

const AUDIT_MSGID: &str = "IHE+RFC-3881";
const BOM: &[u8] = b"\xEF\xBB\xBF";

/// Parse an RFC 5424 syslog message, or bare XML (no header).
pub fn parse(raw: &[u8]) -> Parsed {
    let trimmed = raw.trim_ascii_start();
    if trimmed.starts_with(b"<?xml") || trimmed.starts_with(b"<AuditMessage") {
        return parse_xml_bytes(trimmed);
    }
    match split_syslog(raw) {
        Ok((msgid, body)) => {
            let body = body.strip_prefix(BOM).unwrap_or(body);
            if msgid == AUDIT_MSGID || body.trim_ascii_start().starts_with(b"<") {
                parse_xml_bytes(body)
            } else {
                Parsed::empty(Format::Other)
            }
        }
        Err(e) => Parsed { parse_error: Some(e), ..Parsed::empty(Format::Other) },
    }
}

/// MSGID and MSG of an RFC 5424 message:
/// `<PRI>VERSION SP TIMESTAMP SP HOSTNAME SP APP-NAME SP PROCID SP MSGID SP SD [SP MSG]`.
fn split_syslog(raw: &[u8]) -> Result<(String, &[u8]), String> {
    let rest = raw.strip_prefix(b"<").ok_or("not an RFC 5424 message: no PRI")?;
    let close = rest.iter().take(4).position(|&b| b == b'>').ok_or("not an RFC 5424 message: bad PRI")?;
    let mut rest = &rest[close + 1..];
    let mut fields = Vec::with_capacity(6);
    // VERSION, TIMESTAMP, HOSTNAME, APP-NAME, PROCID, MSGID.
    for _ in 0..6 {
        let end = rest.iter().position(|&b| b == b' ').ok_or("truncated RFC 5424 header")?;
        fields.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    if fields[0] != b"1" {
        return Err("not an RFC 5424 message: version is not 1".into());
    }
    let msgid = String::from_utf8_lossy(fields[5]).into_owned();
    let rest = skip_structured_data(rest)?;
    Ok((msgid, rest.strip_prefix(b" ").unwrap_or(rest)))
}

/// Skip `-` or one or more `[...]` elements, honouring `\]` escapes.
fn skip_structured_data(s: &[u8]) -> Result<&[u8], String> {
    if let Some(rest) = s.strip_prefix(b"-") {
        return Ok(rest);
    }
    let mut i = 0;
    while s.get(i) == Some(&b'[') {
        i += 1;
        loop {
            match s.get(i) {
                None => return Err("unterminated structured data".into()),
                Some(b'\\') => i += 2,
                Some(b']') => {
                    i += 1;
                    break;
                }
                Some(_) => i += 1,
            }
        }
    }
    if i == 0 { Err("missing structured data".into()) } else { Ok(&s[i..]) }
}

fn parse_xml_bytes(body: &[u8]) -> Parsed {
    match std::str::from_utf8(body) {
        Ok(text) => parse_xml(text),
        Err(e) => Parsed { parse_error: Some(format!("message is not UTF-8: {e}")), ..Parsed::empty(Format::DicomXml) },
    }
}

/// The element whose text is being read, if any.
enum TextTarget {
    None,
    ObjectName,
}

pub fn parse_xml(text: &str) -> Parsed {
    let mut out = Parsed::empty(Format::DicomXml);
    let mut reader = Reader::from_str(text);
    let mut in_event_ident = false;
    let mut in_participant = false;
    let mut in_object = false;
    let mut text_target = TextTarget::None;
    let mut name_buf = String::new();
    let mut saw_root = false;

    loop {
        let event = match reader.read_event() {
            Ok(e) => e,
            Err(e) => {
                out.parse_error = Some(format!("XML error at byte {}: {e}", reader.buffer_position()));
                break;
            }
        };
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let empty = matches!(event, Event::Empty(_));
                match e.local_name().as_ref() {
                    b"AuditMessage" => saw_root = true,
                    b"EventIdentification" => {
                        out.action = attr(e, b"EventActionCode");
                        out.event_time = attr(e, b"EventDateTime").and_then(|t| parse_time(&t));
                        out.outcome = attr(e, b"EventOutcomeIndicator").and_then(|o| o.trim().parse().ok());
                        in_event_ident = !empty;
                    }
                    b"EventID" if in_event_ident => out.event_id = code(e),
                    b"EventTypeCode" if in_event_ident => out.event_types.extend(code(e)),
                    b"ActiveParticipant" => {
                        out.participants.push(Participant {
                            user_id: attr(e, b"UserID"),
                            alt_user_id: attr(e, b"AlternativeUserID"),
                            user_name: attr(e, b"UserName"),
                            is_requestor: attr(e, b"UserIsRequestor").map(|v| v.trim() == "true"),
                            role: None,
                            net_access_point: attr(e, b"NetworkAccessPointID"),
                        });
                        in_participant = !empty;
                    }
                    b"RoleIDCode" if in_participant => {
                        if let Some(p) = out.participants.last_mut()
                            && p.role.is_none()
                        {
                            p.role = code(e);
                        }
                    }
                    b"AuditSourceIdentification" => {
                        out.source_id = attr(e, b"AuditSourceID");
                        out.site_id = attr(e, b"AuditEnterpriseSiteID");
                    }
                    b"ParticipantObjectIdentification" => {
                        out.objects.push(Object {
                            type_code: attr(e, b"ParticipantObjectTypeCode").and_then(|v| v.trim().parse().ok()),
                            role: attr(e, b"ParticipantObjectTypeCodeRole").and_then(|v| v.trim().parse().ok()),
                            id_type: None,
                            id: attr(e, b"ParticipantObjectID"),
                            name: None,
                        });
                        in_object = !empty;
                    }
                    b"ParticipantObjectIDTypeCode" if in_object => {
                        if let Some(o) = out.objects.last_mut() {
                            o.id_type = code(e);
                        }
                    }
                    b"ParticipantObjectName" if in_object && !empty => {
                        text_target = TextTarget::ObjectName;
                        name_buf.clear();
                    }
                    _ => {}
                }
            }
            Event::Text(t) => {
                if let TextTarget::ObjectName = text_target
                    && let Ok(s) = t.decode()
                {
                    name_buf.push_str(&s);
                }
            }
            Event::GeneralRef(r) => {
                if let TextTarget::ObjectName = text_target {
                    if let Ok(Some(c)) = r.resolve_char_ref() {
                        name_buf.push(c);
                    } else if let Ok(name) = r.decode()
                        && let Some(s) = quick_xml::escape::resolve_predefined_entity(&name)
                    {
                        name_buf.push_str(s);
                    }
                }
            }
            Event::End(e) => match e.local_name().as_ref() {
                b"EventIdentification" => in_event_ident = false,
                b"ActiveParticipant" => in_participant = false,
                b"ParticipantObjectIdentification" => in_object = false,
                b"ParticipantObjectName" => {
                    if let TextTarget::ObjectName = text_target
                        && let Some(o) = out.objects.last_mut()
                    {
                        o.name = Some(std::mem::take(&mut name_buf));
                    }
                    text_target = TextTarget::None;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }
    }

    if out.parse_error.is_none() && !saw_root {
        out.parse_error = Some("no AuditMessage element".into());
    }
    out
}

fn attr(e: &BytesStart, name: &[u8]) -> Option<String> {
    let a = e.try_get_attribute(name).ok().flatten()?;
    a.normalized_value(XmlVersion::Implicit1_0).ok().map(|v| v.into_owned())
}

/// `code^system` from `csd-code` (DICOM) or `code` (RFC 3881).
fn code(e: &BytesStart) -> Option<String> {
    let c = attr(e, b"csd-code").or_else(|| attr(e, b"code"))?;
    let system = attr(e, b"codeSystemName").unwrap_or_default();
    Some(format!("{c}^{system}"))
}

/// `xs:dateTime` to epoch milliseconds; a time without a zone is taken as UTC.
fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp_millis());
    }
    NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()
        .map(|t| t.and_utc().timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::encode::{SourceIdentity, SyslogHeader, syslog_message, to_xml};
    use crate::audit::event::*;
    use chrono::{TimeZone, Utc};

    fn source() -> SourceIdentity {
        SourceIdentity { audit_source_id: "GW".into(), enterprise_site_id: Some("Site".into()) }
    }

    fn header() -> SyslogHeader {
        SyslogHeader { hostname: "gw".into(), app_name: "dicom-gateway".into(), proc_id: "42".into() }
    }

    fn transferred() -> AuditEvent {
        let mut study = StudyRef::new("1.2.3");
        study.patient = Some(PatientRef { id: "P1".into(), issuer: Some("HOSP".into()), name: Some("Müller & Söhne^Ä".into()) });
        study.sop_classes.insert("1.2.840.10008.5.1.4.1.1.2".into(), 2);
        AuditEvent {
            time: Utc.with_ymd_and_hms(2026, 10, 27, 12, 0, 0).unwrap(),
            kind: EventKind::InstancesTransferred {
                leg: Leg {
                    source: Actor::dicom_node("CT01", Some("10.0.0.5".into()), None),
                    destination: Actor::dicom_node("GW", Some("10.0.0.1".into()), None),
                    requestor: Requestor::Source,
                    credential: None,
                },
                action: DataAction::Create,
                outcome: Outcome::MinorFailure,
                studies: vec![study],
            },
        }
    }

    #[test]
    fn round_trips_an_encoded_message() {
        let event = transferred();
        let raw = syslog_message(&header(), &event.time, &to_xml(&event, &source()));
        let p = parse(&raw);
        assert_eq!(p.parse_error, None);
        assert_eq!(p.format, Format::DicomXml);
        assert_eq!(p.event_id.as_deref(), Some("110104^DCM"));
        assert_eq!(p.action.as_deref(), Some("C"));
        assert_eq!(p.outcome, Some(4));
        assert_eq!(p.event_time, Some(event.time.timestamp_millis()));
        assert_eq!(p.source_id.as_deref(), Some("GW"));
        assert_eq!(p.site_id.as_deref(), Some("Site"));
        assert_eq!(p.participants.len(), 2);
        assert_eq!(p.participants[0].user_id.as_deref(), Some("CT01"));
        assert_eq!(p.participants[0].alt_user_id.as_deref(), Some("AETITLES=CT01"));
        assert_eq!(p.participants[0].is_requestor, Some(true));
        assert_eq!(p.participants[0].role.as_deref(), Some("110153^DCM"));
        assert_eq!(p.participants[1].net_access_point.as_deref(), Some("10.0.0.1"));
        assert_eq!(p.objects.len(), 2);
        assert_eq!(p.objects[0].id.as_deref(), Some("1.2.3"));
        assert_eq!(p.objects[0].id_type.as_deref(), Some("110180^DCM"));
        assert_eq!(p.objects[1].id.as_deref(), Some("P1^^^HOSP"));
        assert_eq!(p.objects[1].id_type.as_deref(), Some("2^RFC-3881"));
        assert_eq!(p.objects[1].type_code, Some(1));
        assert_eq!(p.objects[1].name.as_deref(), Some("Müller & Söhne^Ä"));
    }

    #[test]
    fn every_event_kind_round_trips() {
        let gw = Actor::dicom_node("GW", None, None);
        let leg = Leg { source: gw.clone(), destination: gw.clone(), requestor: Requestor::Source, credential: None };
        let kinds = vec![
            (EventKind::ApplicationActivity { action: AppAction::Stop, application: gw.clone(), launcher: None }, "110100^DCM"),
            (
                EventKind::SecurityAlert {
                    kind: AlertKind::SoftwareConfiguration,
                    outcome: Outcome::Success,
                    reporter: Actor::person("admin", None),
                    performer: None,
                    subject: AlertSubject::Uri("config.toml".into()),
                    detail: "saved".into(),
                },
                "110113^DCM",
            ),
            (
                EventKind::UserAuthentication { logout: false, outcome: Outcome::MinorFailure, user: Actor::person("x", None), authenticator: gw.clone() },
                "110114^DCM",
            ),
            (
                EventKind::Query {
                    leg: leg.clone(),
                    outcome: Outcome::Success,
                    sop_class: "1.2".into(),
                    query: QueryPayload { bytes: b"q".to_vec(), transfer_syntax: None },
                    patient: None,
                },
                "110112^DCM",
            ),
            (EventKind::BeginTransferring { leg: leg.clone(), studies: vec![StudyRef::new("1.2.3")] }, "110102^DCM"),
            (
                EventKind::InstancesAccessed { action: DataAction::Delete, outcome: Outcome::Success, actor: gw.clone(), studies: vec![StudyRef::new("1.2.3")] },
                "110103^DCM",
            ),
            (
                EventKind::PatientRecord {
                    action: DataAction::Update,
                    outcome: Outcome::Success,
                    actor: gw.clone(),
                    patients: vec![PatientRef { id: "P".into(), issuer: None, name: None }],
                },
                "110110^DCM",
            ),
            (EventKind::AuditLogUsed { outcome: Outcome::Success, user: Actor::person("a", None), log_uri: "audit".into() }, "110101^DCM"),
        ];
        for (kind, id) in kinds {
            let event = AuditEvent::now(kind);
            let p = parse(&syslog_message(&header(), &event.time, &to_xml(&event, &source())));
            assert_eq!(p.parse_error, None, "{id}");
            assert_eq!(p.event_id.as_deref(), Some(id));
        }
    }

    #[test]
    fn accepts_bare_xml_and_rfc3881_code_attribute() {
        let xml = r#"<?xml version="1.0"?><AuditMessage><EventIdentification EventActionCode="R" EventDateTime="2026-01-02T03:04:05" EventOutcomeIndicator="0"><EventID code="110112" codeSystemName="DCM"/></EventIdentification></AuditMessage>"#;
        let p = parse(xml.as_bytes());
        assert_eq!(p.parse_error, None);
        assert_eq!(p.event_id.as_deref(), Some("110112^DCM"));
        assert_eq!(p.event_time, Some(Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap().timestamp_millis()));
    }

    #[test]
    fn skips_structured_data() {
        let raw = b"<85>1 2026-10-27T12:00:00Z h app - IHE+RFC-3881 [a b=\"x\\]y\"][c] <AuditMessage/>";
        let p = parse(raw);
        assert_eq!(p.parse_error, None);
        assert_eq!(p.format, Format::DicomXml);
    }

    #[test]
    fn other_syslog_is_kept_as_other() {
        let p = parse(b"<13>1 2026-10-27T12:00:00Z h app - LOGIN - user logged in");
        assert_eq!(p.format, Format::Other);
        assert_eq!(p.parse_error, None);
    }

    #[test]
    fn garbage_is_reported_not_rejected() {
        let p = parse(b"Oct 27 12:00:00 host app: legacy 3164 line");
        assert_eq!(p.format, Format::Other);
        assert!(p.parse_error.is_some());
    }

    #[test]
    fn broken_xml_keeps_what_was_read() {
        let raw = b"<85>1 - h a - IHE+RFC-3881 - <AuditMessage><EventIdentification EventActionCode=\"E\" EventOutcomeIndicator=\"0\"><EventID csd-code=\"110100\" codeSystemName=\"DCM\"/></EventIdentification><ActiveParticipant UserID=";
        let p = parse(raw);
        assert!(p.parse_error.is_some());
        assert_eq!(p.event_id.as_deref(), Some("110100^DCM"));
    }
}
