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
//! Patient management (plan 32): listing patients, and correcting, merging
//! and moving them — with undo.
//!
//! Every operation comes down to one primitive: *set these patient attributes
//! on every instance of these studies*. The files are rewritten (see
//! [`super::modify`]) and each rewrite records the previous values in the
//! file's Original Attributes Sequence, so the files stay the source of
//! truth and a DB rebuild keeps the corrections. The `patient_ops` journal
//! groups the instances of one operation, for the history list, undo, and
//! recovery after a crash.
//!
//! Undo reads the values to restore from the file itself: the last Original
//! Attributes item must be the one the operation wrote (its Attribute
//! Modification DateTime is the operation key). If a later operation changed
//! the instance again, that one has to be undone first.

use anyhow::{anyhow, bail, Context, Result};
use dicom_core::Tag;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use tracing::{info, warn};

use super::changes::NewChange;
use super::modify::{
    encode_element, encode_sequence, encode_text, rewrite, Charset, Edit, FileView, Trace,
    TAG_ATTRIBUTE_MODIFICATION_DATETIME, TAG_ISSUER_OF_PATIENT_ID, TAG_MODIFIED_ATTRIBUTES_SEQUENCE,
    TAG_OTHER_PATIENT_IDS_SEQUENCE, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME,
    TAG_PATIENT_SEX, TAG_SPECIFIC_CHARACTER_SET, TAG_TYPE_OF_PATIENT_ID,
};
use super::ArchiveStore;

/// A patient change in the `/changes` feed: the studies of a patient were
/// corrected, merged or moved. Written once for the old Patient ID and once
/// for the new one, with the study UID; a reader re-queries both.
pub const CHANGE_PATIENT_UPDATED: &str = "PatientUpdated";

/// Most patients one listing returns.
const LIST_LIMIT: usize = 500;

const PATIENT_TAGS: [Tag; 5] = [
    TAG_PATIENT_NAME,
    TAG_PATIENT_ID,
    TAG_ISSUER_OF_PATIENT_ID,
    TAG_PATIENT_BIRTH_DATE,
    TAG_PATIENT_SEX,
];

// ── Types crossing the API ───────────────────────────────────────────────────

/// Patient attributes to set. `None` leaves an attribute as it is; an empty
/// string clears it (Issuer of Patient ID is then removed).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatientValues {
    #[serde(default)]
    pub patient_name: Option<String>,
    #[serde(default)]
    pub patient_id: Option<String>,
    #[serde(default)]
    pub issuer_of_patient_id: Option<String>,
    #[serde(default)]
    pub patient_birth_date: Option<String>,
    #[serde(default)]
    pub patient_sex: Option<String>,
}

impl PatientValues {
    fn by_tag(&self) -> [(Tag, Option<&str>); 5] {
        [
            (TAG_PATIENT_NAME, self.patient_name.as_deref()),
            (TAG_PATIENT_ID, self.patient_id.as_deref()),
            (TAG_ISSUER_OF_PATIENT_ID, self.issuer_of_patient_id.as_deref()),
            (TAG_PATIENT_BIRTH_DATE, self.patient_birth_date.as_deref()),
            (TAG_PATIENT_SEX, self.patient_sex.as_deref()),
        ]
    }

    /// Refuse values that are not valid for their VR, so a bad form entry
    /// never reaches a file.
    pub fn validate(&self) -> Result<()> {
        for (tag, value) in self.by_tag() {
            let Some(v) = value else { continue };
            if v.chars().any(|c| c.is_control() || c == '\\') {
                bail!("{} must not contain control characters or backslashes", tag_name(tag));
            }
            let max = if tag == TAG_PATIENT_NAME { 64 * 5 } else { 64 };
            if v.chars().count() > max {
                bail!("{} is longer than {max} characters", tag_name(tag));
            }
        }
        if let Some(d) = self.patient_birth_date.as_deref()
            && !d.is_empty()
            && chrono::NaiveDate::parse_from_str(d, "%Y%m%d").is_err()
        {
            bail!("Patient's Birth Date must be YYYYMMDD, not \"{d}\"");
        }
        if let Some(s) = self.patient_sex.as_deref()
            && !matches!(s, "" | "M" | "F" | "O")
        {
            bail!("Patient's Sex must be M, F, O or empty, not \"{s}\"");
        }
        if let Some(id) = self.patient_id.as_deref()
            && id.trim().is_empty()
        {
            bail!("Patient ID must not be empty");
        }
        Ok(())
    }
}

fn tag_name(tag: Tag) -> &'static str {
    match tag {
        TAG_PATIENT_NAME => "Patient's Name",
        TAG_PATIENT_ID => "Patient ID",
        TAG_ISSUER_OF_PATIENT_ID => "Issuer of Patient ID",
        TAG_PATIENT_BIRTH_DATE => "Patient's Birth Date",
        TAG_PATIENT_SEX => "Patient's Sex",
        _ => "attribute",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PatientOpKind {
    Correct,
    Merge,
    Move,
    Undo,
}

impl PatientOpKind {
    fn as_str(self) -> &'static str {
        match self {
            PatientOpKind::Correct => "correct",
            PatientOpKind::Merge => "merge",
            PatientOpKind::Move => "move",
            PatientOpKind::Undo => "undo",
        }
    }
}

/// One patient in the listing: every distinct value seen under one Patient
/// ID, so a disagreement between its studies is visible.
#[derive(Debug, Clone, Serialize)]
pub struct PatientSummary {
    pub patient_id: String,
    pub names: Vec<String>,
    pub issuers: Vec<String>,
    pub birth_dates: Vec<String>,
    pub sexes: Vec<String>,
    pub studies: usize,
    pub instances: usize,
    /// The studies under this ID disagree on name, issuer, birth date or sex.
    pub inconsistent: bool,
}

/// One study of a patient.
#[derive(Debug, Clone, Serialize)]
pub struct PatientStudy {
    pub study_instance_uid: String,
    pub study_date: String,
    pub study_description: String,
    pub accession_number: String,
    pub modalities: String,
    pub instances: usize,
    pub patient_name: String,
    pub issuer_of_patient_id: String,
    pub patient_birth_date: String,
    pub patient_sex: String,
}

/// The patient values found in a set of studies, with instance counts — what
/// a preview shows as "old".
#[derive(Debug, Clone, Serialize)]
pub struct ValueVariant {
    pub patient_name: String,
    pub patient_id: String,
    pub issuer_of_patient_id: String,
    pub patient_birth_date: String,
    pub patient_sex: String,
    pub instances: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct PatientOpPreview {
    pub studies: usize,
    pub instances: usize,
    pub current: Vec<ValueVariant>,
}

/// A request to set patient values on a set of studies.
#[derive(Debug, Clone)]
pub struct PatientOpRequest {
    pub kind: PatientOpKind,
    pub studies: Vec<String>,
    pub values: PatientValues,
    /// Record the old Patient ID in Other Patient IDs Sequence when it changes.
    pub add_other_id: bool,
    /// What the history shows (from/to patient, study count); free-form.
    pub summary: serde_json::Value,
    pub requested_by: String,
    /// Modifying System written into the trace.
    pub modifying_system: String,
}

/// An operation, as the history and the progress poll show it.
#[derive(Debug, Clone, Serialize)]
pub struct PatientOp {
    pub id: i64,
    pub op_key: String,
    pub kind: String,
    pub undoes: Option<i64>,
    pub undone_by: Option<i64>,
    pub state: String,
    pub values: serde_json::Value,
    pub summary: serde_json::Value,
    pub requested_by: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
    pub total: usize,
    pub changed: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    /// Whether the history may offer *Undo* now (see [`ArchiveStore::undoable`]).
    pub can_undo: bool,
}

/// What a finished run touched, for the caller to notify FHIR subscribers.
#[derive(Debug, Default)]
pub struct PatientOpOutcome {
    pub op_id: i64,
    pub studies: Vec<String>,
}

/// Live progress of the running operation.
#[derive(Debug, Clone, Default)]
pub(super) struct Progress {
    pub op_id: i64,
    pub changed: usize,
    pub unchanged: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

/// Most error lines one operation keeps.
const MAX_ERRORS: usize = 50;

impl Progress {
    fn error(&mut self, line: String) {
        self.failed += 1;
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(line);
        }
    }
}

/// A started operation, ready to run. Holds the archive's one-operation
/// slot; dropping it frees the slot.
pub struct PatientOpJob {
    store: Arc<ArchiveStore>,
    op_id: i64,
    op_key: String,
    modifying_system: String,
    work: Work,
    instances: Vec<Target>,
}

enum Work {
    Apply { values: PatientValues, add_other_id: bool },
    Undo {
        target_key: String,
        target_id: i64,
        /// Keys of operations that were undone, and of the undos that undid
        /// them: their trace items cancel out and are skipped.
        cancelled: BTreeSet<String>,
    },
}

#[derive(Debug, Clone)]
struct Target {
    sop_instance_uid: String,
    sop_class_uid: String,
    study_instance_uid: String,
    file_path: PathBuf,
    transfer_syntax: String,
    patient_id: Option<String>,
}

impl Drop for PatientOpJob {
    fn drop(&mut self) {
        self.store.patient_op_busy.store(false, Ordering::Release);
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Attribute Modification DateTime for a new operation; doubles as its key.
fn new_op_key() -> String {
    chrono::Local::now().format("%Y%m%d%H%M%S%.6f%z").to_string()
}

fn opt(s: &str) -> Option<&str> {
    if s.is_empty() { None } else { Some(s) }
}

// ── Listing ──────────────────────────────────────────────────────────────────

impl ArchiveStore {
    /// Patients grouped by Patient ID, optionally filtered by a search text
    /// that matches the ID or the name (case-insensitive, substring).
    pub fn list_patients(&self, search: Option<&str>) -> Result<Vec<PatientSummary>> {
        let conn = self.db.get()?;
        let pattern = search
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
        let filter = "WHERE (?1 IS NULL OR COALESCE(patient_id,'') LIKE ?1 ESCAPE '\\' \
                      OR COALESCE(patient_name,'') LIKE ?1 ESCAPE '\\')";

        let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        {
            let mut stmt = conn.prepare(&format!(
                "SELECT COALESCE(patient_id,''), COUNT(DISTINCT study_instance_uid), COUNT(*) \
                   FROM instances {filter} GROUP BY COALESCE(patient_id,'')"
            ))?;
            let rows = stmt.query_map(rusqlite::params![pattern], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize, r.get::<_, i64>(2)? as usize))
            })?;
            for row in rows {
                let (id, studies, instances) = row?;
                counts.insert(id, (studies, instances));
            }
        }
        let mut out: BTreeMap<String, PatientSummary> = BTreeMap::new();
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT COALESCE(patient_id,''), COALESCE(patient_name,''), \
                    COALESCE(issuer_of_patient_id,''), COALESCE(patient_birth_date,''), \
                    COALESCE(patient_sex,'') \
               FROM instances {filter}"
        ))?;
        let rows = stmt.query_map(rusqlite::params![pattern], |r| {
            Ok([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?])
        })?;
        for row in rows {
            let [id, name, issuer, birth, sex] = row?;
            let (studies, instances) = counts.get(&id).copied().unwrap_or_default();
            let entry = out.entry(id.clone()).or_insert_with(|| PatientSummary {
                patient_id: id,
                names: Vec::new(),
                issuers: Vec::new(),
                birth_dates: Vec::new(),
                sexes: Vec::new(),
                studies,
                instances,
                inconsistent: false,
            });
            for (list, value) in [
                (&mut entry.names, name),
                (&mut entry.issuers, issuer),
                (&mut entry.birth_dates, birth),
                (&mut entry.sexes, sex),
            ] {
                if !list.contains(&value) {
                    list.push(value);
                }
            }
        }
        let mut patients: Vec<PatientSummary> = out
            .into_values()
            .map(|mut p| {
                for list in [&mut p.names, &mut p.issuers, &mut p.birth_dates, &mut p.sexes] {
                    list.sort();
                }
                p.inconsistent =
                    p.names.len() > 1 || p.issuers.len() > 1 || p.birth_dates.len() > 1 || p.sexes.len() > 1;
                p
            })
            .collect();
        // Disagreements first: finding them is why the page is opened.
        patients.sort_by(|a, b| b.inconsistent.cmp(&a.inconsistent).then(a.patient_id.cmp(&b.patient_id)));
        patients.truncate(LIST_LIMIT);
        Ok(patients)
    }

    /// The studies filed under one Patient ID (`""` for instances without one).
    pub fn patient_studies(&self, patient_id: &str) -> Result<Vec<PatientStudy>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT study_instance_uid, COALESCE(MAX(study_date),''), COALESCE(MAX(study_description),''), \
                    COALESCE(MAX(accession_number),''), COALESCE(GROUP_CONCAT(DISTINCT modality),''), COUNT(*), \
                    COALESCE(MAX(patient_name),''), COALESCE(MAX(issuer_of_patient_id),''), \
                    COALESCE(MAX(patient_birth_date),''), COALESCE(MAX(patient_sex),'') \
               FROM instances WHERE COALESCE(patient_id,'') = ?1 \
              GROUP BY study_instance_uid ORDER BY 2 DESC, 1",
        )?;
        let rows = stmt.query_map(rusqlite::params![patient_id], |r| {
            Ok(PatientStudy {
                study_instance_uid: r.get(0)?,
                study_date: r.get(1)?,
                study_description: r.get(2)?,
                accession_number: r.get(3)?,
                modalities: r.get(4)?,
                instances: r.get::<_, i64>(5)? as usize,
                patient_name: r.get(6)?,
                issuer_of_patient_id: r.get(7)?,
                patient_birth_date: r.get(8)?,
                patient_sex: r.get(9)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// What an operation on `studies` would touch, from the index.
    pub fn preview_patient_op(&self, studies: &[String]) -> Result<PatientOpPreview> {
        let conn = self.db.get()?;
        let mut variants: BTreeMap<[String; 5], usize> = BTreeMap::new();
        let mut instances = 0usize;
        let mut found = BTreeSet::new();
        let mut stmt = conn.prepare(
            "SELECT COALESCE(patient_name,''), COALESCE(patient_id,''), COALESCE(issuer_of_patient_id,''), \
                    COALESCE(patient_birth_date,''), COALESCE(patient_sex,''), COUNT(*) \
               FROM instances WHERE study_instance_uid = ?1 GROUP BY 1, 2, 3, 4, 5",
        )?;
        for study in studies {
            let rows = stmt.query_map(rusqlite::params![study], |r| {
                Ok(([r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?], r.get::<_, i64>(5)? as usize))
            })?;
            for row in rows {
                let (key, n) = row?;
                found.insert(study.clone());
                instances += n;
                *variants.entry(key).or_default() += n;
            }
        }
        Ok(PatientOpPreview {
            studies: found.len(),
            instances,
            current: variants
                .into_iter()
                .map(|([patient_name, patient_id, issuer_of_patient_id, patient_birth_date, patient_sex], instances)| {
                    ValueVariant { patient_name, patient_id, issuer_of_patient_id, patient_birth_date, patient_sex, instances }
                })
                .collect(),
        })
    }
}

// ── Starting operations ──────────────────────────────────────────────────────

impl ArchiveStore {
    /// Take the one-operation slot, or fail when an operation is running.
    fn claim_patient_slot(&self) -> Result<()> {
        if self
            .patient_op_busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            bail!(PatientOpBusy);
        }
        Ok(())
    }

    /// Start setting `req.values` on every instance of `req.studies`. The
    /// returned job does the work in [`PatientOpJob::run`]; until it is
    /// dropped no other operation can start.
    pub fn begin_patient_op(self: &Arc<Self>, req: PatientOpRequest) -> Result<PatientOpJob> {
        req.values.validate()?;
        if req.studies.is_empty() {
            bail!("no studies selected");
        }
        if req.kind == PatientOpKind::Undo {
            bail!("an undo is started with begin_undo");
        }
        self.claim_patient_slot()?;
        let release = SlotGuard(self);
        let instances = self.targets_for_studies(&req.studies)?;
        if instances.is_empty() {
            bail!("the selected studies have no instances");
        }
        let op_key = new_op_key();
        let values = serde_json::json!({ "values": req.values, "add_other_id": req.add_other_id });
        let op_id = self.insert_op(&op_key, req.kind, None, &values, &req.summary, &req.requested_by, &instances)?;
        std::mem::forget(release);
        info!(op = op_id, kind = req.kind.as_str(), instances = instances.len(), "Patient operation started");
        Ok(PatientOpJob {
            store: Arc::clone(self),
            op_id,
            op_key,
            modifying_system: req.modifying_system,
            work: Work::Apply { values: req.values, add_other_id: req.add_other_id },
            instances,
        })
    }

    /// Start undoing operation `op_id`: every instance it changed gets its
    /// previous values back, as a new operation of kind `undo`.
    pub fn begin_undo(self: &Arc<Self>, op_id: i64, requested_by: &str, modifying_system: &str) -> Result<PatientOpJob> {
        self.claim_patient_slot()?;
        let release = SlotGuard(self);
        let target = self.patient_op(op_id)?.ok_or_else(|| anyhow!("operation {op_id} does not exist"))?;
        if !target.can_undo {
            bail!("operation {op_id} cannot be undone: it was undone already, is still running, or a later operation changed the same instances");
        }
        let instances = self.changed_targets(op_id)?;
        if instances.is_empty() {
            bail!("operation {op_id} changed no instances that are still in the archive");
        }
        let op_key = new_op_key();
        let values = serde_json::json!({ "undoes": op_id });
        let summary = serde_json::json!({ "undoes": op_id, "of": target.summary });
        let new_id = self.insert_op(&op_key, PatientOpKind::Undo, Some(op_id), &values, &summary, requested_by, &instances)?;
        std::mem::forget(release);
        info!(op = new_id, undoes = op_id, instances = instances.len(), "Patient undo started");
        Ok(PatientOpJob {
            store: Arc::clone(self),
            op_id: new_id,
            op_key,
            modifying_system: modifying_system.to_string(),
            work: Work::Undo { target_key: target.op_key, target_id: op_id, cancelled: self.cancelled_keys()? },
            instances,
        })
    }

    /// Continue a failed operation: the instances it has not changed yet are
    /// tried again, under the same key.
    pub fn begin_resume(self: &Arc<Self>, op_id: i64, modifying_system: &str) -> Result<PatientOpJob> {
        self.claim_patient_slot()?;
        let release = SlotGuard(self);
        let op = self.patient_op(op_id)?.ok_or_else(|| anyhow!("operation {op_id} does not exist"))?;
        if op.state != "failed" {
            bail!("only a failed operation can be resumed");
        }
        let work = match op.kind.as_str() {
            "undo" => {
                let target_id = op.undoes.ok_or_else(|| anyhow!("undo without its operation"))?;
                let target = self.patient_op(target_id)?.ok_or_else(|| anyhow!("operation {target_id} is gone"))?;
                Work::Undo { target_key: target.op_key, target_id, cancelled: self.cancelled_keys()? }
            }
            _ => Work::Apply {
                values: serde_json::from_value(op.values["values"].clone()).context("stored values")?,
                add_other_id: op.values["add_other_id"].as_bool().unwrap_or(true),
            },
        };
        let instances = self.unfinished_targets(op_id)?;
        {
            let conn = self.db.get()?;
            conn.execute(
                "UPDATE patient_ops SET state = 'running', finished_at = NULL, failed = 0, errors = '[]' WHERE id = ?1",
                rusqlite::params![op_id],
            )?;
            conn.execute(
                "UPDATE patient_op_instances SET state = 'pending' WHERE op_id = ?1 AND state = 'failed'",
                rusqlite::params![op_id],
            )?;
        }
        std::mem::forget(release);
        info!(op = op_id, instances = instances.len(), "Patient operation resumed");
        Ok(PatientOpJob {
            store: Arc::clone(self),
            op_id,
            op_key: op.op_key,
            modifying_system: modifying_system.to_string(),
            work,
            instances,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_op(
        &self,
        op_key: &str,
        kind: PatientOpKind,
        undoes: Option<i64>,
        values: &serde_json::Value,
        summary: &serde_json::Value,
        requested_by: &str,
        instances: &[Target],
    ) -> Result<i64> {
        let conn = self.db.get()?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO patient_ops (op_key, kind, undoes, state, new_values, summary, requested_by, created_at, total) \
             VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                op_key,
                kind.as_str(),
                undoes,
                values.to_string(),
                summary.to_string(),
                requested_by,
                now_unix(),
                instances.len() as i64
            ],
        )?;
        let op_id = tx.last_insert_rowid();
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO patient_op_instances (op_id, sop_instance_uid, state) VALUES (?1, ?2, 'pending')",
            )?;
            for t in instances {
                stmt.execute(rusqlite::params![op_id, t.sop_instance_uid])?;
            }
        }
        tx.commit()?;
        *self.patient_progress.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Progress { op_id, ..Default::default() });
        Ok(op_id)
    }

    fn query_targets(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<Target>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, |r| {
            Ok(Target {
                sop_instance_uid: r.get(0)?,
                sop_class_uid: r.get(1)?,
                study_instance_uid: r.get(2)?,
                file_path: PathBuf::from(r.get::<_, String>(3)?),
                transfer_syntax: r.get(4)?,
                patient_id: r.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    fn targets_for_studies(&self, studies: &[String]) -> Result<Vec<Target>> {
        let mut out = Vec::new();
        for study in studies.iter().collect::<BTreeSet<_>>() {
            out.extend(self.query_targets(
                "SELECT sop_instance_uid, sop_class_uid, study_instance_uid, file_path, transfer_syntax, patient_id \
                   FROM instances WHERE study_instance_uid = ?1",
                rusqlite::params![study],
            )?);
        }
        Ok(out)
    }

    fn changed_targets(&self, op_id: i64) -> Result<Vec<Target>> {
        self.query_targets(
            "SELECT i.sop_instance_uid, i.sop_class_uid, i.study_instance_uid, i.file_path, i.transfer_syntax, i.patient_id \
               FROM patient_op_instances p JOIN instances i ON i.sop_instance_uid = p.sop_instance_uid \
              WHERE p.op_id = ?1 AND p.state = 'changed'",
            rusqlite::params![op_id],
        )
    }

    fn unfinished_targets(&self, op_id: i64) -> Result<Vec<Target>> {
        self.query_targets(
            "SELECT i.sop_instance_uid, i.sop_class_uid, i.study_instance_uid, i.file_path, i.transfer_syntax, i.patient_id \
               FROM patient_op_instances p JOIN instances i ON i.sop_instance_uid = p.sop_instance_uid \
              WHERE p.op_id = ?1 AND p.state IN ('pending', 'failed')",
            rusqlite::params![op_id],
        )
    }
}

/// Frees the one-operation slot if starting an operation fails half way.
struct SlotGuard<'a>(&'a ArchiveStore);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.0.patient_op_busy.store(false, Ordering::Release);
    }
}

/// Another patient operation is running.
#[derive(Debug)]
pub struct PatientOpBusy;

impl std::fmt::Display for PatientOpBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another patient operation is running")
    }
}

impl std::error::Error for PatientOpBusy {}

// ── Running ──────────────────────────────────────────────────────────────────

/// What happened to one instance.
enum Done {
    Changed,
    Unchanged,
    /// The file is gone (deleted meanwhile): nothing to do.
    Gone,
}

impl PatientOpJob {
    pub fn op_id(&self) -> i64 {
        self.op_id
    }

    /// Do the work, instance by instance. Blocking; call it on a blocking
    /// thread. Returns the studies that changed, for notifications.
    pub fn run(self) -> PatientOpOutcome {
        let store = Arc::clone(&self.store);
        let mut changed_studies: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for target in &self.instances {
            let result = self.one(target);
            let mut progress = store.patient_progress.lock().unwrap_or_else(PoisonError::into_inner);
            let progress = progress.get_or_insert_with(Progress::default);
            match result {
                Ok((Done::Changed, new_patient_id)) => {
                    progress.changed += 1;
                    let ids = changed_studies.entry(target.study_instance_uid.clone()).or_default();
                    ids.insert(target.patient_id.clone().unwrap_or_default());
                    ids.insert(new_patient_id);
                }
                Ok((Done::Unchanged, _)) => progress.unchanged += 1,
                Ok((Done::Gone, _)) => progress.unchanged += 1,
                Err(e) => {
                    warn!(sop_instance = %target.sop_instance_uid, error = %format!("{e:#}"), "Patient operation: instance failed");
                    progress.error(format!("{}: {e:#}", target.sop_instance_uid));
                    let _ = store.set_instance_state(self.op_id, &target.sop_instance_uid, "failed");
                }
            }
        }
        if let Err(e) = store.finish_op(self.op_id, &self.work, &changed_studies) {
            warn!(op = self.op_id, error = %format!("{e:#}"), "Patient operation: could not record its end");
        }
        PatientOpOutcome { op_id: self.op_id, studies: changed_studies.into_keys().collect() }
    }

    /// Change one instance; returns what happened and its Patient ID now.
    fn one(&self, target: &Target) -> Result<(Done, String)> {
        if !target.file_path.exists() {
            self.store.set_instance_state(self.op_id, &target.sop_instance_uid, "gone")?;
            return Ok((Done::Gone, String::new()));
        }
        let view = FileView::open(&target.file_path, &target.transfer_syntax)?;
        let edits = match &self.work {
            Work::Apply { values, add_other_id } => {
                if last_trace_key(&view)?.as_deref() == Some(self.op_key.as_str()) {
                    // A resumed operation that already reached this instance.
                    BTreeMap::new()
                } else {
                    plan_apply(&view, values, *add_other_id)?
                }
            }
            Work::Undo { target_key, target_id, cancelled } => {
                if last_trace_key(&view)?.as_deref() == Some(self.op_key.as_str()) {
                    BTreeMap::new() // a resumed undo that already reached this instance
                } else {
                    plan_undo(&view, target_key, *target_id, cancelled)?
                }
            }
        };
        if edits.is_empty() {
            let state = if last_trace_key(&view)?.as_deref() == Some(self.op_key.as_str()) { "changed" } else { "unchanged" };
            self.store.reindex_patient(&target.sop_instance_uid, &target.file_path, &target.transfer_syntax, self.op_id, state)?;
            let done = if state == "changed" { Done::Changed } else { Done::Unchanged };
            return Ok((done, current_patient_id(&view)?));
        }
        let trace = Trace { datetime: &self.op_key, modifying_system: &self.modifying_system };
        rewrite(&view, &edits, &trace, &target.sop_class_uid, &target.sop_instance_uid)?;
        let new_id = self.store.reindex_patient(
            &target.sop_instance_uid,
            &target.file_path,
            &target.transfer_syntax,
            self.op_id,
            "changed",
        )?;
        Ok((Done::Changed, new_id))
    }
}

/// The current value of each patient attribute, trimmed; `""` when absent.
fn current_values(view: &FileView) -> Result<BTreeMap<Tag, String>> {
    let obj = view.decode(&PATIENT_TAGS)?;
    Ok(PATIENT_TAGS
        .iter()
        .map(|tag| {
            let value = obj
                .element(*tag)
                .ok()
                .and_then(|e| e.value().to_str().ok().map(|s| s.trim().trim_end_matches('\0').trim().to_string()))
                .unwrap_or_default();
            (*tag, value)
        })
        .collect())
}

fn current_patient_id(view: &FileView) -> Result<String> {
    Ok(current_values(view)?.remove(&TAG_PATIENT_ID).unwrap_or_default())
}

/// Attribute Modification DateTime of the newest Original Attributes item.
fn last_trace_key(view: &FileView) -> Result<Option<String>> {
    let Some(last) = view.original_attributes_items()?.last().copied() else {
        return Ok(None);
    };
    item_datetime(view, last)
}

fn item_datetime(view: &FileView, item: (usize, usize)) -> Result<Option<String>> {
    let head = view.head();
    Ok(view
        .item_elements(item)?
        .into_iter()
        .find(|e| e.tag == TAG_ATTRIBUTE_MODIFICATION_DATETIME)
        .map(|e| String::from_utf8_lossy(e.value(head)).trim_end_matches(['\0', ' ']).to_string()))
}

/// The edits that set `values` on this instance; empty when it already has
/// them.
fn plan_apply(view: &FileView, values: &PatientValues, add_other_id: bool) -> Result<BTreeMap<Tag, Edit>> {
    let explicit = view.explicit;
    let charset = view.charset();
    let current = current_values(view)?;
    let mut edits = BTreeMap::new();
    let mut wants_utf8 = false;
    let mut texts: Vec<(Tag, &str)> = Vec::new();

    for (tag, value) in values.by_tag() {
        let Some(new) = value.map(str::trim) else { continue };
        if current.get(&tag).map(String::as_str) == Some(new) {
            continue;
        }
        if new.is_empty() && tag == TAG_ISSUER_OF_PATIENT_ID {
            edits.insert(tag, Edit::Remove);
            continue;
        }
        if encode_text(new, &charset)?.is_none() {
            wants_utf8 = true;
        }
        texts.push((tag, new));
    }

    let old_id = current.get(&TAG_PATIENT_ID).cloned().unwrap_or_default();
    let id_changes = texts.iter().any(|(t, _)| *t == TAG_PATIENT_ID);
    if id_changes && add_other_id && !old_id.is_empty() {
        let old_issuer = current.get(&TAG_ISSUER_OF_PATIENT_ID).cloned().unwrap_or_default();
        if let Some(seq) = other_ids_with(view, &old_id, &old_issuer)? {
            edits.insert(TAG_OTHER_PATIENT_IDS_SEQUENCE, Edit::Set(seq));
        }
    }

    // A file without a character set holds ASCII only, which is valid UTF-8:
    // declaring ISO_IR 192 lets a non-ASCII value in without changing the
    // meaning of anything else in it.
    let charset = if wants_utf8 {
        edits.insert(
            TAG_SPECIFIC_CHARACTER_SET,
            Edit::Set(encode_element(TAG_SPECIFIC_CHARACTER_SET, *b"CS", b"ISO_IR 192", explicit)),
        );
        Charset::Utf8
    } else {
        charset
    };
    for (tag, text) in texts {
        let bytes = encode_text(text, &charset)?.ok_or_else(|| anyhow!("cannot encode \"{text}\""))?;
        edits.insert(tag, Edit::Set(encode_element(tag, super::modify::vr_of(tag), &bytes, explicit)));
    }
    Ok(edits)
}

/// The Other Patient IDs Sequence with one more item for `old_id`, or `None`
/// when it already lists that ID.
fn other_ids_with(view: &FileView, old_id: &str, old_issuer: &str) -> Result<Option<Vec<u8>>> {
    let explicit = view.explicit;
    let head = view.head();
    let items = view.sequence_items(TAG_OTHER_PATIENT_IDS_SEQUENCE)?;
    for item in &items {
        let elements = view.item_elements(*item)?;
        let text = |tag: Tag| {
            elements
                .iter()
                .find(|e| e.tag == tag)
                .map(|e| String::from_utf8_lossy(e.value(head)).trim_end_matches(['\0', ' ']).trim().to_string())
                .unwrap_or_default()
        };
        if text(TAG_PATIENT_ID) == old_id && text(TAG_ISSUER_OF_PATIENT_ID) == old_issuer {
            return Ok(None);
        }
    }
    let charset = view.charset();
    let encode = |tag: Tag, value: &str| -> Result<Vec<u8>> {
        // An ID that the file's character set cannot hold is stored lossily
        // rather than failing the whole change.
        let bytes = encode_text(value, &charset)?.unwrap_or_else(|| value.bytes().filter(u8::is_ascii).collect());
        Ok(encode_element(tag, *b"LO", &bytes, explicit))
    };
    let mut new_item = encode(TAG_PATIENT_ID, old_id)?;
    if !old_issuer.is_empty() {
        new_item.extend(encode(TAG_ISSUER_OF_PATIENT_ID, old_issuer)?);
    }
    new_item.extend(encode_element(TAG_TYPE_OF_PATIENT_ID, *b"CS", b"TEXT", explicit));
    let mut all: Vec<&[u8]> = items.iter().map(|(s, e)| &head[*s..*e]).collect();
    all.push(&new_item);
    Ok(Some(encode_sequence(TAG_OTHER_PATIENT_IDS_SEQUENCE, all, explicit)))
}

/// The edits that restore what operation `key` replaced on this instance.
///
/// The newest trace item that does not belong to a cancelled pair (an
/// operation and the undo that undid it) must be the operation's own.
fn plan_undo(view: &FileView, key: &str, op_id: i64, cancelled: &BTreeSet<String>) -> Result<BTreeMap<Tag, Edit>> {
    let mut keyed = Vec::new();
    for item in view.original_attributes_items()? {
        keyed.push((item, item_datetime(view, item)?.unwrap_or_default()));
    }
    let Some((last, last_key)) = keyed.iter().rev().find(|(_, k)| !cancelled.contains(k)).cloned() else {
        bail!("the file has no record of operation {op_id}");
    };
    if last_key != key {
        if keyed.iter().any(|(_, k)| k == key) {
            bail!("a later change to this instance has to be undone first");
        }
        bail!("the file has no record of operation {op_id}");
    }
    let head = view.head();
    let elements = view.item_elements(last)?;
    let modified = elements
        .iter()
        .find(|e| e.tag == TAG_MODIFIED_ATTRIBUTES_SEQUENCE)
        .ok_or_else(|| anyhow!("the record of operation {op_id} lists no previous values"))?;
    let Some(previous) = view.nested_items(modified)?.first().copied() else {
        bail!("the record of operation {op_id} lists no previous values");
    };
    let mut edits = BTreeMap::new();
    for element in view.item_elements(previous)? {
        // The character set is never narrowed again: the trace items added
        // since may hold values only the wider one can express.
        if element.tag == TAG_SPECIFIC_CHARACTER_SET {
            continue;
        }
        let empty = element.value(head).is_empty();
        let edit = if empty && matches!(element.tag, TAG_ISSUER_OF_PATIENT_ID | TAG_OTHER_PATIENT_IDS_SEQUENCE) {
            Edit::Remove
        } else {
            Edit::Set(element.raw(head).to_vec())
        };
        edits.insert(element.tag, edit);
    }
    Ok(edits)
}

// ── Journal ──────────────────────────────────────────────────────────────────

impl ArchiveStore {
    fn set_instance_state(&self, op_id: i64, sop_uid: &str, state: &str) -> Result<()> {
        let conn = self.db.get()?;
        conn.execute(
            "UPDATE patient_op_instances SET state = ?3 WHERE op_id = ?1 AND sop_instance_uid = ?2",
            rusqlite::params![op_id, sop_uid, state],
        )?;
        Ok(())
    }

    /// Refresh an instance's patient columns from its file and record its
    /// state in the journal, in one transaction. Returns the Patient ID now.
    fn reindex_patient(&self, sop_uid: &str, path: &std::path::Path, ts: &str, op_id: i64, state: &str) -> Result<String> {
        let view = FileView::open(path, ts)?;
        let values = current_values(&view)?;
        let get = |tag: Tag| values.get(&tag).map(String::as_str).and_then(opt);
        // A rewrite grows the file by its Original Attributes item; a failed
        // stat leaves the size NULL for a size query to fill in later.
        let file_size = std::fs::metadata(path).ok().map(|m| m.len() as i64);
        let conn = self.db.get()?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE instances SET patient_name = ?2, patient_id = ?3, issuer_of_patient_id = ?4, \
                    patient_birth_date = ?5, patient_sex = ?6, file_size = ?7 WHERE sop_instance_uid = ?1",
            rusqlite::params![
                sop_uid,
                get(TAG_PATIENT_NAME),
                get(TAG_PATIENT_ID),
                get(TAG_ISSUER_OF_PATIENT_ID),
                get(TAG_PATIENT_BIRTH_DATE),
                get(TAG_PATIENT_SEX),
                file_size
            ],
        )?;
        tx.execute(
            "UPDATE patient_op_instances SET state = ?3 WHERE op_id = ?1 AND sop_instance_uid = ?2",
            rusqlite::params![op_id, sop_uid, state],
        )?;
        // The file was rewritten: what was read from it before is stale.
        Self::forget_attrs(&tx, sop_uid)?;
        tx.commit()?;
        Ok(get(TAG_PATIENT_ID).unwrap_or_default().to_string())
    }

    /// Record the end of a run: counts, state, the undo link, and the
    /// `PatientUpdated` entries of the change feed — in one transaction.
    fn finish_op(&self, op_id: i64, work: &Work, studies: &BTreeMap<String, BTreeSet<String>>) -> Result<()> {
        let progress = self
            .patient_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        let conn = self.db.get()?;
        let tx = conn.unchecked_transaction()?;
        let (changed, unchanged, failed): (i64, i64, i64) = tx.query_row(
            "SELECT COALESCE(SUM(state = 'changed'), 0), COALESCE(SUM(state IN ('unchanged', 'gone')), 0), \
                    COALESCE(SUM(state IN ('failed', 'pending')), 0) \
               FROM patient_op_instances WHERE op_id = ?1",
            rusqlite::params![op_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let state = if failed > 0 { "failed" } else { "done" };
        tx.execute(
            "UPDATE patient_ops SET state = ?2, finished_at = ?3, changed = ?4, unchanged = ?5, failed = ?6, errors = ?7 \
              WHERE id = ?1",
            rusqlite::params![
                op_id,
                state,
                now_unix(),
                changed,
                unchanged,
                failed,
                serde_json::to_string(&progress.errors)?
            ],
        )?;
        if let Work::Undo { target_id, .. } = work
            && failed == 0
        {
            tx.execute(
                "UPDATE patient_ops SET undone_by = ?2 WHERE id = ?1",
                rusqlite::params![target_id, op_id],
            )?;
        }
        if self.changes_enabled() {
            for (study, ids) in studies {
                for id in ids {
                    Self::record_change_on(
                        &tx,
                        &NewChange {
                            change_type: CHANGE_PATIENT_UPDATED,
                            patient_id: opt(id).map(str::to_string),
                            study_instance_uid: Some(study.clone()),
                            ..Default::default()
                        },
                    )?;
                }
            }
        }
        tx.commit()?;
        info!(op = op_id, state, changed, unchanged, failed, "Patient operation finished");
        Ok(())
    }

    /// One operation, with live progress while it runs.
    pub fn patient_op(&self, op_id: i64) -> Result<Option<PatientOp>> {
        Ok(self.query_ops("WHERE id = ?1", rusqlite::params![op_id])?.into_iter().next())
    }

    /// The journal, newest first.
    pub fn patient_ops(&self, limit: usize) -> Result<Vec<PatientOp>> {
        self.query_ops("ORDER BY id DESC LIMIT ?1", rusqlite::params![limit as i64])
    }

    fn query_ops(&self, tail: &str, params: impl rusqlite::Params) -> Result<Vec<PatientOp>> {
        let mut ops = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare(&format!(
                "SELECT id, op_key, kind, undoes, undone_by, state, new_values, summary, requested_by, \
                        created_at, finished_at, total, changed, unchanged, failed, errors \
                   FROM patient_ops {tail}"
            ))?;
            let rows = stmt.query_map(params, |r| {
                let json = |s: String| serde_json::from_str(&s).unwrap_or(serde_json::Value::Null);
                Ok(PatientOp {
                    id: r.get(0)?,
                    op_key: r.get(1)?,
                    kind: r.get(2)?,
                    undoes: r.get(3)?,
                    undone_by: r.get(4)?,
                    state: r.get(5)?,
                    values: json(r.get(6)?),
                    summary: json(r.get(7)?),
                    requested_by: r.get(8)?,
                    created_at: r.get(9)?,
                    finished_at: r.get(10)?,
                    total: r.get::<_, i64>(11)? as usize,
                    changed: r.get::<_, i64>(12)? as usize,
                    unchanged: r.get::<_, i64>(13)? as usize,
                    failed: r.get::<_, i64>(14)? as usize,
                    errors: serde_json::from_str(&r.get::<_, String>(15)?).unwrap_or_default(),
                    can_undo: false,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let live = self.patient_progress.lock().unwrap_or_else(PoisonError::into_inner).clone();
        for op in &mut ops {
            if let Some(p) = live.as_ref().filter(|p| p.op_id == op.id) {
                op.changed = p.changed;
                op.unchanged = p.unchanged;
                op.failed = p.failed;
                op.errors = p.errors.clone();
            }
            op.can_undo = self.undoable(op)?;
        }
        Ok(ops)
    }

    /// Whether *Undo* can be offered: the operation has finished, changed
    /// something, was not undone, and no later operation touched any of the
    /// instances it changed (the files would refuse the undo anyway; this
    /// only spares the operator a run that fails).
    fn undoable(&self, op: &PatientOp) -> Result<bool> {
        if op.state == "running" || op.undone_by.is_some() || op.changed == 0 {
            return Ok(false);
        }
        // A later operation blocks unless it was undone, or is the undo of a
        // later operation (the pair cancels out).
        let conn = self.db.get()?;
        let later: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT o.id) FROM patient_op_instances mine \
               JOIN patient_op_instances other ON other.sop_instance_uid = mine.sop_instance_uid \
                    AND other.op_id > mine.op_id AND other.state = 'changed' \
               JOIN patient_ops o ON o.id = other.op_id \
               LEFT JOIN patient_ops t ON t.id = o.undoes \
              WHERE mine.op_id = ?1 AND mine.state = 'changed' \
                AND o.undone_by IS NULL \
                AND NOT (o.undoes IS NOT NULL AND o.undoes > ?1 AND t.undone_by = o.id)",
            rusqlite::params![op.id],
            |r| r.get(0),
        )?;
        Ok(later == 0)
    }

    /// Keys of every undone operation and of the undo that undid it.
    fn cancelled_keys(&self) -> Result<BTreeSet<String>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT u.op_key, t.op_key FROM patient_ops u JOIN patient_ops t ON t.id = u.undoes \
              WHERE t.undone_by = u.id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = BTreeSet::new();
        for row in rows {
            let (a, b) = row?;
            out.insert(a);
            out.insert(b);
        }
        Ok(out)
    }

    /// Recover from a crash during an operation (called on open): every
    /// instance still `pending` is re-read from its file — the rewrite may
    /// have happened before its row was updated — and the operation is
    /// marked `failed`, for the operator to resume or undo.
    pub(super) fn recover_patient_ops(&self) -> Result<()> {
        let running: Vec<(i64, String, Option<i64>)> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare("SELECT id, op_key, undoes FROM patient_ops WHERE state = 'running'")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for (op_id, op_key, undoes) in running {
            let pending = self.query_targets(
                "SELECT i.sop_instance_uid, i.sop_class_uid, i.study_instance_uid, i.file_path, i.transfer_syntax, i.patient_id \
                   FROM patient_op_instances p JOIN instances i ON i.sop_instance_uid = p.sop_instance_uid \
                  WHERE p.op_id = ?1 AND p.state = 'pending'",
                rusqlite::params![op_id],
            )?;
            for t in &pending {
                let rewritten = FileView::open(&t.file_path, &t.transfer_syntax)
                    .and_then(|v| last_trace_key(&v))
                    .map(|k| k.as_deref() == Some(op_key.as_str()))
                    .unwrap_or(false);
                if rewritten {
                    let _ = self.reindex_patient(&t.sop_instance_uid, &t.file_path, &t.transfer_syntax, op_id, "changed");
                }
            }
            *self.patient_progress.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(Progress { op_id, ..Default::default() });
            let work = match undoes {
                Some(target_id) => Work::Undo { target_key: String::new(), target_id, cancelled: BTreeSet::new() },
                None => Work::Apply { values: PatientValues::default(), add_other_id: false },
            };
            self.finish_op(op_id, &work, &BTreeMap::new())?;
            warn!(op = op_id, "Patient operation was interrupted; marked failed (resume or undo it on the Patients page)");
        }
        Ok(())
    }

    /// Whether the archive holds any instance of `study_uid`.
    pub fn study_exists(&self, study_uid: &str) -> Result<bool> {
        let conn = self.db.get()?;
        Ok(conn
            .query_row(
                "SELECT 1 FROM instances WHERE study_instance_uid = ?1 LIMIT 1",
                rusqlite::params![study_uid],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }
}

#[cfg(test)]
#[path = "patients_tests.rs"]
mod tests;
