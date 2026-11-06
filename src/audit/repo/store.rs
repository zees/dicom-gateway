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
//! The audit repository's SQLite store (plan 44 A2).
//!
//! Every record is linked to the one before it by a SHA-256 hash, so an edit
//! or a deletion in the middle of the log is detectable. That is tamper
//! *evidence*: whoever can write the file can rebuild the whole chain, and
//! removing the newest records leaves no gap behind. Only a copy of the
//! chain head kept elsewhere guards against either.
//!
//! The API is synchronous; async callers go through `spawn_blocking`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params, params_from_iter};
use sha2::{Digest, Sha256};

use super::parse::{self, Parsed};
use super::schema;

/// How a record reached the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Local,
    Tls,
    Udp,
    Fhir,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Local => "local",
            Transport::Tls => "tls",
            Transport::Udp => "udp",
            Transport::Fhir => "fhir",
        }
    }
}

/// A message on its way in.
#[derive(Debug, Clone)]
pub struct Incoming {
    pub received_at: i64,
    /// `local`, or the peer's address.
    pub origin: String,
    pub origin_subject: Option<String>,
    pub transport: Transport,
    pub raw: Vec<u8>,
}

impl Incoming {
    pub fn local(raw: Vec<u8>) -> Self {
        Incoming {
            received_at: chrono::Utc::now().timestamp_millis(),
            origin: "local".into(),
            origin_subject: None,
            transport: Transport::Local,
            raw,
        }
    }
}

/// Search criteria; every field narrows, `None` leaves it open.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Event time range, ms since epoch, `to` exclusive.
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// `code^system`, e.g. `110104^DCM`.
    pub event_id: Option<String>,
    pub outcome: Option<i64>,
    /// A participant's UserID or AE title.
    pub user: Option<String>,
    /// Patient ID, with or without the `^^^issuer` part.
    pub patient: Option<String>,
    pub study: Option<String>,
    pub source_id: Option<String>,
    pub origin: Option<String>,
    /// `Some(true)`: only records that did not parse.
    pub parse_error: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RecordSummary {
    pub seq: i64,
    pub received_at: i64,
    pub event_time: Option<i64>,
    pub event_id: Option<String>,
    pub action: Option<String>,
    pub outcome: Option<i64>,
    pub source_id: Option<String>,
    pub origin: String,
    pub transport: String,
    pub format: String,
    pub parse_error: Option<String>,
    /// UserID of the requesting participant.
    pub requestor: Option<String>,
    /// Patient participant object IDs, comma separated.
    pub patients: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub summary: RecordSummary,
    pub origin_subject: Option<String>,
    pub event_types: Vec<String>,
    pub site_id: Option<String>,
    pub truncated: bool,
    pub participants: Vec<parse::Participant>,
    pub objects: Vec<parse::Object>,
    pub raw: Vec<u8>,
    pub hash: String,
}

/// One stored record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    pub seq: i64,
    /// `false` when it was stored with a `parse_error`.
    pub parsed: bool,
}

/// Where a chain check stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainBreak {
    pub seq: i64,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub checked: u64,
    pub last_seq: Option<i64>,
    pub broken: Option<ChainBreak>,
}

const VERIFY_PAGE: i64 = 1000;
const ZERO_HASH: [u8; 32] = [0; 32];

pub struct AuditRepo {
    path: PathBuf,
    writer: Mutex<Connection>,
    max_message: usize,
}

impl AuditRepo {
    /// Open or create the database at `path`. Messages longer than
    /// `max_message` bytes are stored truncated and flagged.
    pub fn open(path: &Path, max_message: usize) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("Cannot restrict {}", dir.display()))?;
            }
        }
        let conn = Connection::open(path)
            .with_context(|| format!("Cannot open audit repository: {}", path.display()))?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .context("Failed to configure SQLite pragmas")?;
        schema::init(&conn)?;
        Ok(AuditRepo { path: path.to_path_buf(), writer: Mutex::new(conn), max_message })
    }

    fn reader(&self) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("Cannot open audit repository: {}", self.path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        Ok(conn)
    }

    /// Store `batch` in one transaction and return the assigned seqs.
    pub fn insert(&self, batch: Vec<Incoming>) -> Result<Vec<i64>> {
        Ok(self.insert_reporting(batch)?.into_iter().map(|s| s.seq).collect())
    }

    /// [`Self::insert`], saying for each record whether it parsed.
    pub fn insert_reporting(&self, batch: Vec<Incoming>) -> Result<Vec<Stored>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let (mut seq, mut prev) = head(&tx)?;
        let mut seqs = Vec::with_capacity(batch.len());
        for mut msg in batch {
            let truncated = msg.raw.len() > self.max_message;
            if truncated {
                msg.raw.truncate(self.max_message);
            }
            let parsed = parse::parse(&msg.raw);
            seq += 1;
            let hash = chain_hash(&prev, seq, &msg);
            insert_one(&tx, seq, &msg, &parsed, truncated, &hash)?;
            prev = hash;
            seqs.push(Stored { seq, parsed: parsed.parse_error.is_none() });
        }
        tx.commit()?;
        Ok(seqs)
    }

    /// The newest record's seq; `None` for an empty log.
    pub fn head_seq(&self) -> Result<Option<i64>> {
        let conn = self.reader()?;
        Ok(conn.query_row("SELECT MAX(seq) FROM records", [], |r| r.get(0))?)
    }

    /// Newest first. `before` is the seq to continue below (cursor paging).
    pub fn search(&self, f: &Filter, before: Option<i64>, limit: usize) -> Result<Vec<RecordSummary>> {
        let mut q = Query { sql: format!("{SUMMARY_SELECT} WHERE 1=1"), args: Vec::new() };
        if let Some(b) = before {
            q.and(" AND r.seq < ?", [b.into()]);
        }
        if let Some(v) = f.from {
            q.and(" AND r.event_time >= ?", [v.into()]);
        }
        if let Some(v) = f.to {
            q.and(" AND r.event_time < ?", [v.into()]);
        }
        if let Some(v) = &f.event_id {
            q.and(" AND r.event_id = ?", [v.clone().into()]);
        }
        if let Some(v) = f.outcome {
            q.and(" AND r.outcome = ?", [v.into()]);
        }
        if let Some(v) = &f.source_id {
            q.and(" AND r.source_id = ?", [v.clone().into()]);
        }
        if let Some(v) = &f.origin {
            // A sender's address alone matches every port it sent from.
            let prefix = match v.trim().trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V6(ip)) => format!("[{ip}]:%"),
                Ok(ip) => format!("{ip}:%"),
                Err(_) => v.clone(),
            };
            q.and(" AND (r.origin = ? OR r.origin LIKE ?)", [v.clone().into(), prefix.into()]);
        }
        match f.parse_error {
            Some(true) => q.sql.push_str(" AND r.parse_error IS NOT NULL"),
            Some(false) => q.sql.push_str(" AND r.parse_error IS NULL"),
            None => {}
        }
        if let Some(v) = &f.user {
            q.and(
                " AND r.seq IN (SELECT seq FROM participants WHERE user_id = ? OR alt_user_id = ?)",
                [v.clone().into(), format!("AETITLES={v}").into()],
            );
        }
        if let Some(v) = &f.patient {
            q.and(
                " AND r.seq IN (SELECT seq FROM objects
                    WHERE id_type = '2^RFC-3881' AND (id = ? OR id LIKE ? ESCAPE '\\'))",
                [v.clone().into(), format!("{}^%", like_escape(v)).into()],
            );
        }
        if let Some(v) = &f.study {
            q.and(" AND r.seq IN (SELECT seq FROM objects WHERE id_type = '110180^DCM' AND id = ?)", [v.clone().into()]);
        }
        q.and(" ORDER BY r.seq DESC LIMIT ?", [(limit.clamp(1, 1000) as i64).into()]);

        let conn = self.reader()?;
        let mut stmt = conn.prepare(&q.sql)?;
        let rows = stmt.query_map(params_from_iter(q.args.iter()), summary_from_row)?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }

    pub fn get(&self, seq: i64) -> Result<Option<Record>> {
        let conn = self.reader()?;
        let sql = format!("{SUMMARY_SELECT} WHERE r.seq = ?1");
        let Some(summary) = conn.query_row(&sql, [seq], summary_from_row).optional()? else {
            return Ok(None);
        };
        let mut record = conn.query_row(
            "SELECT origin_subject, event_types, site_id, truncated, raw, hash FROM records WHERE seq = ?1",
            [seq],
            |r| {
                Ok(Record {
                    summary,
                    origin_subject: r.get(0)?,
                    event_types: r
                        .get::<_, Option<String>>(1)?
                        .and_then(|t| serde_json::from_str(&t).ok())
                        .unwrap_or_default(),
                    site_id: r.get(2)?,
                    truncated: r.get(3)?,
                    participants: Vec::new(),
                    objects: Vec::new(),
                    raw: r.get(4)?,
                    hash: hex::encode(r.get::<_, Vec<u8>>(5)?),
                })
            },
        )?;
        let mut stmt = conn.prepare(
            "SELECT user_id, alt_user_id, user_name, is_requestor, role, net_access_point
             FROM participants WHERE seq = ?1 ORDER BY rowid",
        )?;
        record.participants = stmt
            .query_map([seq], |r| {
                Ok(parse::Participant {
                    user_id: r.get(0)?,
                    alt_user_id: r.get(1)?,
                    user_name: r.get(2)?,
                    is_requestor: r.get(3)?,
                    role: r.get(4)?,
                    net_access_point: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt =
            conn.prepare("SELECT type, role, id_type, id, name FROM objects WHERE seq = ?1 ORDER BY rowid")?;
        record.objects = stmt
            .query_map([seq], |r| {
                Ok(parse::Object {
                    type_code: r.get(0)?,
                    role: r.get(1)?,
                    id_type: r.get(2)?,
                    id: r.get(3)?,
                    name: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Some(record))
    }

    /// Check the chain from `from` (or from the anchor) to the newest record.
    /// Reads in pages, so a long log does not hold one read transaction.
    pub fn verify(&self, from: Option<i64>) -> Result<Verified> {
        let conn = self.reader()?;
        let (anchor_seq, anchor_hash) = anchor(&conn)?;
        let start = from.map_or(anchor_seq + 1, |f| f.max(anchor_seq + 1));
        let mut prev: Vec<u8> = if start == anchor_seq + 1 {
            anchor_hash
        } else {
            match conn
                .query_row("SELECT hash FROM records WHERE seq = ?1", [start - 1], |r| r.get(0))
                .optional()?
            {
                Some(h) => h,
                None => {
                    return Ok(Verified {
                        checked: 0,
                        last_seq: None,
                        broken: Some(ChainBreak { seq: start - 1, reason: "record missing".into() }),
                    });
                }
            }
        };

        let mut expected = start;
        let mut checked = 0u64;
        let mut stmt = conn.prepare(
            "SELECT seq, received_at, origin, origin_subject, transport, raw, hash
             FROM records WHERE seq >= ?1 ORDER BY seq LIMIT ?2",
        )?;
        loop {
            let page = stmt
                .query_map(params![expected, VERIFY_PAGE], |r| {
                    let transport: String = r.get(4)?;
                    Ok((
                        r.get::<_, i64>(0)?,
                        Incoming {
                            received_at: r.get(1)?,
                            origin: r.get(2)?,
                            origin_subject: r.get(3)?,
                            transport: transport_from_str(&transport),
                            raw: r.get(5)?,
                        },
                        r.get::<_, Vec<u8>>(6)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if page.is_empty() {
                break;
            }
            for (seq, msg, stored) in page {
                if seq != expected {
                    let reason = format!("records {expected}..{} missing", seq - 1);
                    return Ok(Verified { checked, last_seq: Some(expected - 1), broken: Some(ChainBreak { seq: expected, reason }) });
                }
                let hash = chain_hash(&prev, seq, &msg);
                if hash != stored {
                    return Ok(Verified {
                        checked,
                        last_seq: Some(seq - 1),
                        broken: Some(ChainBreak { seq, reason: "hash does not match the record".into() }),
                    });
                }
                prev = hash;
                expected += 1;
                checked += 1;
            }
        }
        Ok(Verified { checked, last_seq: (expected > start).then_some(expected - 1), broken: None })
    }

    /// Delete the oldest records received before `cutoff` (ms since epoch)
    /// and move the chain anchor to the last one deleted. Stops at the first
    /// record received at or after `cutoff`, so the log stays a contiguous
    /// run of seqs even if the clock once went backwards.
    pub fn prune(&self, cutoff: i64) -> Result<usize> {
        let mut conn = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction()?;
        let keep_from: Option<i64> =
            tx.query_row("SELECT MIN(seq) FROM records WHERE received_at >= ?1", [cutoff], |r| r.get(0))?;
        let keep_from = match keep_from {
            Some(k) => k,
            None => match tx.query_row("SELECT MAX(seq) FROM records", [], |r| r.get::<_, Option<i64>>(0))? {
                Some(max) => max + 1,
                None => return Ok(0),
            },
        };
        let last_deleted = keep_from - 1;
        let anchor_hash: Option<Vec<u8>> = tx
            .query_row("SELECT hash FROM records WHERE seq = ?1", [last_deleted], |r| r.get(0))
            .optional()?;
        let Some(anchor_hash) = anchor_hash else { return Ok(0) };
        tx.execute("DELETE FROM participants WHERE seq < ?1", [keep_from])?;
        tx.execute("DELETE FROM objects WHERE seq < ?1", [keep_from])?;
        let n = tx.execute("DELETE FROM records WHERE seq < ?1", [keep_from])?;
        tx.execute(
            "UPDATE chain SET anchor_seq = ?1, anchor_hash = ?2 WHERE id = 1",
            params![last_deleted, anchor_hash],
        )?;
        tx.commit()?;
        Ok(n)
    }
}

const SUMMARY_SELECT: &str = "SELECT r.seq, r.received_at, r.event_time, r.event_id, r.action, r.outcome,
        r.source_id, r.origin, r.transport, r.format, r.parse_error,
        (SELECT user_id FROM participants p WHERE p.seq = r.seq AND p.is_requestor = 1 LIMIT 1),
        (SELECT group_concat(id, ', ') FROM objects o WHERE o.seq = r.seq AND o.id_type = '2^RFC-3881')
     FROM records r";

fn summary_from_row(r: &rusqlite::Row) -> rusqlite::Result<RecordSummary> {
    Ok(RecordSummary {
        seq: r.get(0)?,
        received_at: r.get(1)?,
        event_time: r.get(2)?,
        event_id: r.get(3)?,
        action: r.get(4)?,
        outcome: r.get(5)?,
        source_id: r.get(6)?,
        origin: r.get(7)?,
        transport: r.get(8)?,
        format: r.get(9)?,
        parse_error: r.get(10)?,
        requestor: r.get(11)?,
        patients: r.get(12)?,
    })
}

/// SQL with numbered placeholders, built clause by clause.
struct Query {
    sql: String,
    args: Vec<Value>,
}

impl Query {
    /// Append `clause`, numbering each `?` in it and binding `values` in order.
    fn and<const N: usize>(&mut self, clause: &str, values: [Value; N]) {
        let mut values = values.into_iter();
        for c in clause.chars() {
            if c == '?' {
                self.args.push(values.next().expect("one value per placeholder"));
                self.sql.push_str(&format!("?{}", self.args.len()));
            } else {
                self.sql.push(c);
            }
        }
        debug_assert!(values.next().is_none(), "one placeholder per value");
    }
}

fn transport_from_str(s: &str) -> Transport {
    match s {
        "tls" => Transport::Tls,
        "udp" => Transport::Udp,
        "fhir" => Transport::Fhir,
        _ => Transport::Local,
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

fn anchor(conn: &Connection) -> Result<(i64, Vec<u8>)> {
    conn.query_row("SELECT anchor_seq, anchor_hash FROM chain WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .context("audit repository has no chain anchor")
}

/// The newest seq and hash, or the anchor when the log is empty.
fn head(tx: &Transaction) -> Result<(i64, Vec<u8>)> {
    let newest = tx
        .query_row("SELECT seq, hash FROM records ORDER BY seq DESC LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    match newest {
        Some(h) => Ok(h),
        None => anchor(tx),
    }
}

/// SHA-256 over the previous hash and everything about the record that is not
/// derived from `raw`. Variable-length fields are length-prefixed so no two
/// records hash the same input.
fn chain_hash(prev: &[u8], seq: i64, msg: &Incoming) -> Vec<u8> {
    fn field(h: &mut Sha256, bytes: Option<&[u8]>) {
        match bytes {
            Some(b) => {
                h.update((b.len() as u64).to_be_bytes());
                h.update(b);
            }
            None => h.update(u64::MAX.to_be_bytes()),
        }
    }
    let mut h = Sha256::new();
    h.update(if prev.is_empty() { &ZERO_HASH[..] } else { prev });
    h.update(seq.to_be_bytes());
    h.update(msg.received_at.to_be_bytes());
    field(&mut h, Some(msg.origin.as_bytes()));
    field(&mut h, msg.origin_subject.as_deref().map(str::as_bytes));
    field(&mut h, Some(msg.transport.as_str().as_bytes()));
    field(&mut h, Some(&msg.raw));
    h.finalize().to_vec()
}

fn insert_one(
    tx: &Transaction,
    seq: i64,
    msg: &Incoming,
    p: &Parsed,
    truncated: bool,
    hash: &[u8],
) -> Result<()> {
    let event_types = (!p.event_types.is_empty())
        .then(|| serde_json::to_string(&p.event_types))
        .transpose()
        .map_err(|e| anyhow!("event types: {e}"))?;
    tx.execute(
        "INSERT INTO records (seq, received_at, event_time, origin, origin_subject, transport, format,
             event_id, event_types, action, outcome, source_id, site_id, parse_error, truncated, raw, hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            seq,
            msg.received_at,
            p.event_time,
            msg.origin,
            msg.origin_subject,
            msg.transport.as_str(),
            p.format.as_str(),
            p.event_id,
            event_types,
            p.action,
            p.outcome,
            p.source_id,
            p.site_id,
            p.parse_error,
            truncated,
            msg.raw,
            hash,
        ],
    )?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO participants (seq, user_id, alt_user_id, user_name, is_requestor, role, net_access_point)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for a in &p.participants {
        stmt.execute(params![seq, a.user_id, a.alt_user_id, a.user_name, a.is_requestor, a.role, a.net_access_point])?;
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO objects (seq, type, role, id_type, id, name) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for o in &p.objects {
        stmt.execute(params![seq, o.type_code, o.role, o.id_type, o.id, o.name])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::encode::{SourceIdentity, SyslogHeader, syslog_message, to_xml};
    use crate::audit::event::*;

    fn repo(dir: &tempfile::TempDir) -> AuditRepo {
        AuditRepo::open(&dir.path().join("audit").join("audit.db"), 65536).unwrap()
    }

    /// A sender is found by its address whatever port each connection came
    /// from; `local` still means the gateway's own records.
    #[test]
    fn the_origin_filter_matches_a_sender_by_address() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(&dir);
        let from = |origin: &str| Incoming { origin: origin.into(), transport: Transport::Tls, ..Incoming::local(b"x".to_vec()) };
        let stored = repo
            .insert_reporting(vec![
                Incoming::local(b"<1>1 - - - - - - x".to_vec()),
                from("10.0.0.5:40001"),
                from("10.0.0.5:40002"),
                from("10.0.0.50:40001"),
                from("[fd00::5]:514"),
            ])
            .unwrap();
        assert!(stored[0].parsed, "syslog that is not an audit message still parses");
        assert!(!stored[1].parsed, "`x` is not syslog at all");
        let seqs = |origin: &str| -> Vec<i64> {
            let f = Filter { origin: Some(origin.into()), ..Default::default() };
            repo.search(&f, None, 10).unwrap().iter().map(|r| r.seq).collect()
        };
        assert_eq!(seqs("10.0.0.5"), [3, 2]);
        assert_eq!(seqs("10.0.0.5:40001"), [2]);
        assert_eq!(seqs("fd00::5"), [5]);
        assert_eq!(seqs("local"), [1]);
    }

    fn message(study: &str, patient: &str, ae: &str) -> Vec<u8> {
        let mut s = StudyRef::new(study);
        s.patient = Some(PatientRef { id: patient.into(), issuer: Some("HOSP".into()), name: None });
        s.sop_classes.insert("1.2.840.10008.5.1.4.1.1.2".into(), 1);
        let event = AuditEvent::now(EventKind::InstancesTransferred {
            leg: Leg {
                source: Actor::dicom_node(ae, Some("10.0.0.5".into()), None),
                destination: Actor::dicom_node("GW", None, None),
                requestor: Requestor::Source,
                credential: None,
            },
            action: DataAction::Create,
            outcome: Outcome::Success,
            studies: vec![s],
        });
        let source = SourceIdentity { audit_source_id: "GW".into(), enterprise_site_id: None };
        let header = SyslogHeader { hostname: "gw".into(), app_name: "dicom-gateway".into(), proc_id: "1".into() };
        syslog_message(&header, &event.time, &to_xml(&event, &source))
    }

    fn at(received_at: i64, raw: Vec<u8>) -> Incoming {
        Incoming { received_at, ..Incoming::local(raw) }
    }

    #[test]
    fn stores_parses_and_finds() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(&dir);
        let first = message("1.2.3", "P1", "CT01");
        let seqs = repo
            .insert(vec![
                Incoming::local(first.clone()),
                Incoming::local(message("1.2.4", "P2", "MR01")),
                Incoming::local(b"<13>1 - h a - OTHER - hello".to_vec()),
            ])
            .unwrap();
        assert_eq!(seqs, vec![1, 2, 3]);

        let all = repo.search(&Filter::default(), None, 10).unwrap();
        assert_eq!(all.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![3, 2, 1]);
        assert_eq!(all[2].requestor.as_deref(), Some("CT01"));
        assert_eq!(all[2].patients.as_deref(), Some("P1^^^HOSP"));
        assert_eq!(all[0].format, "other");

        let by_patient = repo.search(&Filter { patient: Some("P2".into()), ..Default::default() }, None, 10).unwrap();
        assert_eq!(by_patient.len(), 1);
        assert_eq!(by_patient[0].seq, 2);

        let by_study = repo.search(&Filter { study: Some("1.2.3".into()), ..Default::default() }, None, 10).unwrap();
        assert_eq!(by_study.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1]);

        let by_user = repo.search(&Filter { user: Some("MR01".into()), ..Default::default() }, None, 10).unwrap();
        assert_eq!(by_user.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![2]);

        let by_event = repo
            .search(&Filter { event_id: Some("110104^DCM".into()), ..Default::default() }, None, 10)
            .unwrap();
        assert_eq!(by_event.len(), 2);

        let page = repo.search(&Filter::default(), Some(3), 1).unwrap();
        assert_eq!(page.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![2]);

        let rec = repo.get(1).unwrap().unwrap();
        assert_eq!(rec.participants.len(), 2);
        assert_eq!(rec.objects.len(), 2);
        assert_eq!(rec.raw, first, "stored unchanged");
        assert!(repo.get(99).unwrap().is_none());
    }

    #[test]
    fn patient_filter_does_not_treat_wildcards_as_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(&dir);
        repo.insert(vec![Incoming::local(message("1.2.3", "P1", "CT01"))]).unwrap();
        let hits = repo.search(&Filter { patient: Some("P%".into()), ..Default::default() }, None, 10).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn unparsable_and_oversized_messages_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let repo = AuditRepo::open(&dir.path().join("a.db"), 64).unwrap();
        repo.insert(vec![Incoming::local(b"not syslog".to_vec()), Incoming::local(message("1.2.3", "P1", "CT01"))])
            .unwrap();
        let bad = repo.search(&Filter { parse_error: Some(true), ..Default::default() }, None, 10).unwrap();
        assert_eq!(bad.len(), 2, "the truncated message no longer parses either");
        let rec = repo.get(2).unwrap().unwrap();
        assert!(rec.truncated);
        assert_eq!(rec.raw.len(), 64);
    }

    #[test]
    fn chain_verifies_and_catches_edits_and_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        let repo = AuditRepo::open(&path, 65536).unwrap();
        for batch in 0..5 {
            let msgs = (0..200).map(|i| Incoming::local(message(&format!("1.2.{batch}.{i}"), "P", "CT"))).collect();
            repo.insert(msgs).unwrap();
        }
        let ok = repo.verify(None).unwrap();
        assert_eq!(ok.checked, 1000);
        assert_eq!(ok.last_seq, Some(1000));
        assert_eq!(ok.broken, None);
        assert_eq!(repo.verify(Some(900)).unwrap().checked, 101);

        let raw = Connection::open(&path).unwrap();
        raw.execute("UPDATE records SET raw = X'00' WHERE seq = 437", []).unwrap();
        let broken = repo.verify(None).unwrap();
        assert_eq!(broken.broken.as_ref().map(|b| b.seq), Some(437));
        assert_eq!(broken.checked, 436);

        raw.execute("UPDATE records SET origin = 'elsewhere' WHERE seq = 437", []).unwrap();
        raw.execute("DELETE FROM records WHERE seq = 300", []).unwrap();
        let gap = repo.verify(None).unwrap();
        assert_eq!(gap.broken, Some(ChainBreak { seq: 300, reason: "records 300..300 missing".into() }));
    }

    #[test]
    fn prune_moves_the_anchor_and_the_chain_still_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let repo = repo(&dir);
        repo.insert((0..10).map(|i| at(1_000 + i, message("1.2.3", "P", "CT"))).collect()).unwrap();
        // A record from a clock that went backwards stays, and so does
        // everything after the first record that is new enough.
        repo.insert(vec![at(2_000, message("1.2.3", "P", "CT")), at(1_001, message("1.2.3", "P", "CT"))]).unwrap();

        assert_eq!(repo.prune(1_005).unwrap(), 5);
        let v = repo.verify(None).unwrap();
        assert_eq!(v.broken, None);
        assert_eq!(v.checked, 7);
        assert_eq!(repo.search(&Filter::default(), None, 100).unwrap().len(), 7);

        // New records continue the chain after a prune.
        assert_eq!(repo.insert(vec![Incoming::local(message("1.2.3", "P", "CT"))]).unwrap(), vec![13]);
        assert_eq!(repo.verify(None).unwrap().broken, None);

        // Pruning everything keeps the anchor at the newest record.
        assert_eq!(repo.prune(i64::MAX).unwrap(), 8);
        assert_eq!(repo.verify(None).unwrap(), Verified { checked: 0, last_seq: None, broken: None });
        assert_eq!(repo.insert(vec![Incoming::local(message("1.2.3", "P", "CT"))]).unwrap(), vec![14]);
        assert_eq!(repo.verify(None).unwrap().broken, None);
        assert_eq!(repo.prune(0).unwrap(), 0);
    }

    #[test]
    fn reopening_keeps_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        {
            let repo = repo(&dir);
            repo.insert(vec![Incoming::local(message("1.2.3", "P", "CT"))]).unwrap();
        }
        let repo = repo(&dir);
        assert_eq!(repo.insert(vec![Incoming::local(message("1.2.3", "P", "CT"))]).unwrap(), vec![2]);
        assert_eq!(repo.verify(None).unwrap().checked, 2);
    }
}
