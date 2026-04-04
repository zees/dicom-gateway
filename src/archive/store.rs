//! Local DICOM archive backed by SQLite + filesystem.
//!
//! All public methods are synchronous and must be called from within
//! `tokio::task::block_in_place` (or a dedicated blocking thread).

use anyhow::{anyhow, Context, Result};
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use rusqlite::Connection;
use std::{path::PathBuf, sync::Mutex};
use tracing::{debug, info};

use crate::dimse::mapping::{
    TAG_ACCESSION_NUMBER, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_MODALITY,
    TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_QUERY_RETRIEVE_LEVEL, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID,
    TAG_SERIES_NUMBER, TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID, TAG_STUDY_DATE,
    TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
};

// ── Schema ─────────────────────────────────────────────────────────────────────

const CREATE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS instances (
    sop_instance_uid     TEXT NOT NULL PRIMARY KEY,
    sop_class_uid        TEXT NOT NULL,
    transfer_syntax      TEXT NOT NULL,
    file_path            TEXT NOT NULL,
    study_instance_uid   TEXT NOT NULL,
    study_date           TEXT,
    study_time           TEXT,
    accession_number     TEXT,
    study_description    TEXT,
    study_id             TEXT,
    patient_name         TEXT,
    patient_id           TEXT,
    patient_birth_date   TEXT,
    patient_sex          TEXT,
    series_instance_uid  TEXT NOT NULL,
    series_number        TEXT,
    series_description   TEXT,
    modality             TEXT,
    instance_number      TEXT
);
CREATE INDEX IF NOT EXISTS idx_study_uid   ON instances(study_instance_uid);
CREATE INDEX IF NOT EXISTS idx_series_uid  ON instances(series_instance_uid);
CREATE INDEX IF NOT EXISTS idx_patient_id  ON instances(patient_id);
CREATE INDEX IF NOT EXISTS idx_study_date  ON instances(study_date);
";

// ── Public row types ──────────────────────────────────────────────────────────

pub struct StudyRow {
    pub study_instance_uid: String,
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub modalities_in_study: Option<String>,
}

pub struct SeriesRow {
    pub series_instance_uid: String,
    pub study_instance_uid: String,
    pub modality: Option<String>,
    pub series_description: Option<String>,
    pub series_number: Option<String>,
}

pub struct InstanceRow {
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub series_instance_uid: String,
    pub study_instance_uid: String,
    pub instance_number: Option<String>,
}

pub struct StoredInstance {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub file_path: PathBuf,
    pub transfer_syntax: String,
}

pub struct InstanceMetadata {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub series_number: Option<String>,
    pub series_description: Option<String>,
    pub modality: Option<String>,
    pub instance_number: Option<String>,
}

pub struct CfindFilters {
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub study_instance_uid: Option<String>,
    pub modality: Option<String>,
    pub series_description: Option<String>,
    pub series_instance_uid: Option<String>,
    pub series_number: Option<String>,
    pub sop_class_uid: Option<String>,
    pub sop_instance_uid: Option<String>,
    pub instance_number: Option<String>,
}

// ── ArchiveStore ──────────────────────────────────────────────────────────────

pub struct ArchiveStore {
    db: Mutex<Connection>,
    pub dir: PathBuf,
}

// rusqlite::Connection is Send since 0.25. Mutex<Connection> is Sync when
// Connection: Send, but Connection is !Sync by design. We only ever access
// the connection while holding the mutex, so this is safe.
unsafe impl Sync for ArchiveStore {}

impl ArchiveStore {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Cannot create archive directory: {}", dir.display()))?;

        let db_path = dir.join("archive.db");
        let conn = Connection::open(&db_path)
            .with_context(|| format!("Cannot open archive DB: {}", db_path.display()))?;

        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .context("Failed to configure SQLite pragmas")?;
        conn.execute_batch(CREATE_SCHEMA_SQL)
            .context("Failed to create archive schema")?;

        info!(db = %db_path.display(), "Archive database opened");
        Ok(Self { db: Mutex::new(conn), dir })
    }

    pub fn store_instance(
        &self,
        raw_bytes: &[u8],
        transfer_syntax: &str,
        meta: &InstanceMetadata,
    ) -> Result<()> {
        let study_dir = sanitize_uid(&meta.study_instance_uid);
        let series_dir = sanitize_uid(&meta.series_instance_uid);
        let file_dir = self.dir.join(&study_dir).join(&series_dir);
        std::fs::create_dir_all(&file_dir)
            .with_context(|| format!("Cannot create directory: {}", file_dir.display()))?;

        let file_path = file_dir.join(format!("{}.dcm", sanitize_uid(&meta.sop_instance_uid)));
        std::fs::write(&file_path, raw_bytes)
            .with_context(|| format!("Cannot write DICOM file: {}", file_path.display()))?;
        debug!(path = %file_path.display(), "DICOM file written");

        let file_path_str = file_path.to_string_lossy().to_string();
        let conn = self.db.lock().map_err(|_| anyhow!("Archive DB mutex poisoned"))?;
        conn.execute(
            "INSERT OR REPLACE INTO instances (
                sop_instance_uid, sop_class_uid, transfer_syntax, file_path,
                study_instance_uid, study_date, study_time, accession_number,
                study_description, study_id, patient_name, patient_id,
                patient_birth_date, patient_sex, series_instance_uid,
                series_number, series_description, modality, instance_number
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
            rusqlite::params![
                meta.sop_instance_uid, meta.sop_class_uid, transfer_syntax, file_path_str,
                meta.study_instance_uid, meta.study_date, meta.study_time,
                meta.accession_number, meta.study_description, meta.study_id,
                meta.patient_name, meta.patient_id, meta.patient_birth_date, meta.patient_sex,
                meta.series_instance_uid, meta.series_number, meta.series_description,
                meta.modality, meta.instance_number,
            ],
        ).context("Failed to insert instance into archive DB")?;

        info!(sop_instance = %meta.sop_instance_uid, study = %meta.study_instance_uid,
              "Instance stored in archive");
        Ok(())
    }

    // ── C-FIND queries ─────────────────────────────────────────────────────────

    pub fn find_studies(&self, f: &CfindFilters) -> Result<Vec<StudyRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("patient_name", &f.patient_name, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);
        add_text_filter("patient_birth_date", &f.patient_birth_date, &mut wheres, &mut params);
        add_text_filter("patient_sex", &f.patient_sex, &mut wheres, &mut params);
        add_date_filter("study_date", &f.study_date, &mut wheres, &mut params);
        add_text_filter("study_time", &f.study_time, &mut wheres, &mut params);
        add_text_filter("accession_number", &f.accession_number, &mut wheres, &mut params);
        add_text_filter("study_description", &f.study_description, &mut wheres, &mut params);
        add_text_filter("study_id", &f.study_id, &mut wheres, &mut params);
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("modality", &f.modality, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        let sql = format!(
            "SELECT study_instance_uid, patient_name, patient_id, patient_birth_date,
             patient_sex, study_date, study_time, accession_number, study_description,
             study_id, GROUP_CONCAT(DISTINCT modality) AS modalities_in_study
             FROM instances WHERE {} GROUP BY study_instance_uid",
            where_str
        );

        let conn = self.db.lock().map_err(|_| anyhow!("Archive DB mutex poisoned"))?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(StudyRow {
                study_instance_uid: row.get(0)?,
                patient_name: row.get(1)?,
                patient_id: row.get(2)?,
                patient_birth_date: row.get(3)?,
                patient_sex: row.get(4)?,
                study_date: row.get(5)?,
                study_time: row.get(6)?,
                accession_number: row.get(7)?,
                study_description: row.get(8)?,
                study_id: row.get(9)?,
                modalities_in_study: row.get(10)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn find_series(&self, f: &CfindFilters) -> Result<Vec<SeriesRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("patient_name", &f.patient_name, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);
        add_text_filter("modality", &f.modality, &mut wheres, &mut params);
        add_text_filter("series_description", &f.series_description, &mut wheres, &mut params);
        add_text_filter("series_instance_uid", &f.series_instance_uid, &mut wheres, &mut params);
        add_text_filter("series_number", &f.series_number, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        let sql = format!(
            "SELECT DISTINCT series_instance_uid, study_instance_uid, modality,
             series_description, series_number FROM instances WHERE {}",
            where_str
        );

        let conn = self.db.lock().map_err(|_| anyhow!("Archive DB mutex poisoned"))?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(SeriesRow {
                series_instance_uid: row.get(0)?,
                study_instance_uid: row.get(1)?,
                modality: row.get(2)?,
                series_description: row.get(3)?,
                series_number: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn find_instances(&self, f: &CfindFilters) -> Result<Vec<InstanceRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("series_instance_uid", &f.series_instance_uid, &mut wheres, &mut params);
        add_text_filter("sop_instance_uid", &f.sop_instance_uid, &mut wheres, &mut params);
        add_text_filter("sop_class_uid", &f.sop_class_uid, &mut wheres, &mut params);
        add_text_filter("instance_number", &f.instance_number, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        let sql = format!(
            "SELECT sop_instance_uid, sop_class_uid, series_instance_uid,
             study_instance_uid, instance_number FROM instances WHERE {}",
            where_str
        );

        let conn = self.db.lock().map_err(|_| anyhow!("Archive DB mutex poisoned"))?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(InstanceRow {
                sop_instance_uid: row.get(0)?,
                sop_class_uid: row.get(1)?,
                series_instance_uid: row.get(2)?,
                study_instance_uid: row.get(3)?,
                instance_number: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    // ── C-GET retrieval ────────────────────────────────────────────────────────

    pub fn get_instances_for_study(&self, study_uid: &str) -> Result<Vec<StoredInstance>> {
        self.query_stored(
            "SELECT sop_class_uid, sop_instance_uid, file_path, transfer_syntax
             FROM instances WHERE study_instance_uid = ?",
            rusqlite::params![study_uid],
        )
    }

    pub fn get_instances_for_series(&self, series_uid: &str) -> Result<Vec<StoredInstance>> {
        self.query_stored(
            "SELECT sop_class_uid, sop_instance_uid, file_path, transfer_syntax
             FROM instances WHERE series_instance_uid = ?",
            rusqlite::params![series_uid],
        )
    }

    pub fn get_instance(&self, sop_uid: &str) -> Result<Vec<StoredInstance>> {
        self.query_stored(
            "SELECT sop_class_uid, sop_instance_uid, file_path, transfer_syntax
             FROM instances WHERE sop_instance_uid = ?",
            rusqlite::params![sop_uid],
        )
    }

    fn query_stored(&self, sql: &str, params: impl rusqlite::Params) -> Result<Vec<StoredInstance>> {
        let conn = self.db.lock().map_err(|_| anyhow!("Archive DB mutex poisoned"))?;
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params, |row| {
            Ok(StoredInstance {
                sop_class_uid: row.get(0)?,
                sop_instance_uid: row.get(1)?,
                file_path: PathBuf::from(row.get::<_, String>(2)?),
                transfer_syntax: row.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

// ── C-FIND filter extraction ──────────────────────────────────────────────────

pub fn cfind_to_archive_filters(identifier: &InMemDicomObject) -> CfindFilters {
    CfindFilters {
        patient_name:       tag_filter_value(identifier, TAG_PATIENT_NAME),
        patient_id:         tag_filter_value(identifier, TAG_PATIENT_ID),
        patient_birth_date: tag_filter_value(identifier, TAG_PATIENT_BIRTH_DATE),
        patient_sex:        tag_filter_value(identifier, TAG_PATIENT_SEX),
        study_date:         tag_filter_value(identifier, TAG_STUDY_DATE),
        study_time:         tag_filter_value(identifier, TAG_STUDY_TIME),
        accession_number:   tag_filter_value(identifier, TAG_ACCESSION_NUMBER),
        study_description:  tag_filter_value(identifier, TAG_STUDY_DESCRIPTION),
        study_id:           tag_filter_value(identifier, TAG_STUDY_ID),
        study_instance_uid: tag_filter_value(identifier, TAG_STUDY_INSTANCE_UID),
        modality:           tag_filter_value(identifier, TAG_MODALITY),
        series_description: tag_filter_value(identifier, TAG_SERIES_DESCRIPTION),
        series_instance_uid:tag_filter_value(identifier, TAG_SERIES_INSTANCE_UID),
        series_number:      tag_filter_value(identifier, TAG_SERIES_NUMBER),
        sop_class_uid:      tag_filter_value(identifier, TAG_SOP_CLASS_UID),
        sop_instance_uid:   tag_filter_value(identifier, TAG_SOP_INSTANCE_UID),
        instance_number:    tag_filter_value(identifier, TAG_INSTANCE_NUMBER),
    }
}

fn tag_filter_value(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let val = obj.element(tag).ok()?.value().to_str().ok()?;
    let v = val.trim();
    if v.is_empty() || v == "*" { None } else { Some(v.to_string()) }
}

// ── C-FIND response dataset builders ─────────────────────────────────────────

pub fn study_row_to_cfind_dataset(row: &StudyRow) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID, VR::UI, Some(&row.study_instance_uid)));
    obj.put(elem_opt(TAG_PATIENT_NAME,        VR::PN, row.patient_name.as_deref()));
    obj.put(elem_opt(TAG_PATIENT_ID,          VR::LO, row.patient_id.as_deref()));
    obj.put(elem_opt(TAG_PATIENT_BIRTH_DATE,  VR::DA, row.patient_birth_date.as_deref()));
    obj.put(elem_opt(TAG_PATIENT_SEX,         VR::CS, row.patient_sex.as_deref()));
    obj.put(elem_opt(TAG_STUDY_DATE,          VR::DA, row.study_date.as_deref()));
    obj.put(elem_opt(TAG_STUDY_TIME,          VR::TM, row.study_time.as_deref()));
    obj.put(elem_opt(TAG_ACCESSION_NUMBER,    VR::SH, row.accession_number.as_deref()));
    obj.put(elem_opt(TAG_STUDY_DESCRIPTION,   VR::LO, row.study_description.as_deref()));
    obj.put(elem_opt(TAG_STUDY_ID,            VR::SH, row.study_id.as_deref()));

    let mods: Vec<String> = row.modalities_in_study
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    obj.put(DataElement::new(TAG_MODALITIES_IN_STUDY, VR::CS, PrimitiveValue::Strs(mods.into())));
    Ok(obj)
}

pub fn series_row_to_cfind_dataset(row: &SeriesRow) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL,  VR::CS, "SERIES"));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,   VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,    VR::UI, Some(&row.study_instance_uid)));
    obj.put(elem_opt(TAG_MODALITY,              VR::CS, row.modality.as_deref()));
    obj.put(elem_opt(TAG_SERIES_DESCRIPTION,    VR::LO, row.series_description.as_deref()));
    obj.put(elem_opt(TAG_SERIES_NUMBER,         VR::IS, row.series_number.as_deref()));
    Ok(obj)
}

pub fn instance_row_to_cfind_dataset(row: &InstanceRow) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL,  VR::CS, "IMAGE"));
    obj.put(elem_opt(TAG_SOP_INSTANCE_UID,      VR::UI, Some(&row.sop_instance_uid)));
    obj.put(elem_opt(TAG_SOP_CLASS_UID,         VR::UI, Some(&row.sop_class_uid)));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,   VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,    VR::UI, Some(&row.study_instance_uid)));
    obj.put(elem_opt(TAG_INSTANCE_NUMBER,       VR::IS, row.instance_number.as_deref()));
    Ok(obj)
}

// ── Metadata extraction ───────────────────────────────────────────────────────

pub fn extract_instance_metadata(obj: &InMemDicomObject) -> Result<InstanceMetadata> {
    Ok(InstanceMetadata {
        sop_class_uid:      required_str(obj, TAG_SOP_CLASS_UID,      "SOPClassUID")?,
        sop_instance_uid:   required_str(obj, TAG_SOP_INSTANCE_UID,   "SOPInstanceUID")?,
        study_instance_uid: required_str(obj, TAG_STUDY_INSTANCE_UID, "StudyInstanceUID")?,
        series_instance_uid:required_str(obj, TAG_SERIES_INSTANCE_UID,"SeriesInstanceUID")?,
        patient_name:       optional_str(obj, TAG_PATIENT_NAME),
        patient_id:         optional_str(obj, TAG_PATIENT_ID),
        patient_birth_date: optional_str(obj, TAG_PATIENT_BIRTH_DATE),
        patient_sex:        optional_str(obj, TAG_PATIENT_SEX),
        study_date:         optional_str(obj, TAG_STUDY_DATE),
        study_time:         optional_str(obj, TAG_STUDY_TIME),
        accession_number:   optional_str(obj, TAG_ACCESSION_NUMBER),
        study_description:  optional_str(obj, TAG_STUDY_DESCRIPTION),
        study_id:           optional_str(obj, TAG_STUDY_ID),
        series_number:      optional_str(obj, TAG_SERIES_NUMBER),
        series_description: optional_str(obj, TAG_SERIES_DESCRIPTION),
        modality:           optional_str(obj, TAG_MODALITY),
        instance_number:    optional_str(obj, TAG_INSTANCE_NUMBER),
    })
}

fn required_str(obj: &InMemDicomObject, tag: Tag, name: &str) -> Result<String> {
    obj.element(tag)
        .ok()
        .and_then(|e| e.value().to_str().ok().map(|s| s.trim().trim_end_matches('\0').to_string()))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing required DICOM tag {} ({})", tag, name))
}

fn optional_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let s = obj.element(tag).ok()?.value().to_str().ok()?;
    let t = s.trim().trim_end_matches('\0');
    if t.is_empty() { None } else { Some(t.to_string()) }
}

// ── Dataset element builders ──────────────────────────────────────────────────

fn elem_str(tag: Tag, vr: VR, value: &str) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::Str(value.to_string()))
}

fn elem_opt(tag: Tag, vr: VR, value: Option<&str>) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::Str(value.unwrap_or("").to_string()))
}

// ── SQL filter helpers ────────────────────────────────────────────────────────

fn add_text_filter(
    field: &str,
    val: &Option<String>,
    wheres: &mut Vec<String>,
    params: &mut Vec<String>,
) {
    let Some(val) = val else { return };
    let val = val.trim();
    if val.is_empty() || val == "*" { return; }
    let (pattern, is_like) = dicom_to_sql_like(val);
    if is_like {
        wheres.push(format!("{} LIKE ? ESCAPE '\\'", field));
    } else {
        wheres.push(format!("{} = ?", field));
    }
    params.push(pattern);
}

fn add_date_filter(
    field: &str,
    val: &Option<String>,
    wheres: &mut Vec<String>,
    params: &mut Vec<String>,
) {
    let Some(val) = val else { return };
    let val = val.trim();
    if val.is_empty() || val == "*" { return; }

    if val.contains('-') && val.chars().all(|c| c.is_ascii_digit() || c == '-') {
        if let Some((start, end)) = val.split_once('-') {
            match (start.is_empty(), end.is_empty()) {
                (false, false) => {
                    wheres.push(format!("{} BETWEEN ? AND ?", field));
                    params.push(start.to_string());
                    params.push(end.to_string());
                    return;
                }
                (true, false) => {
                    wheres.push(format!("{} <= ?", field));
                    params.push(end.to_string());
                    return;
                }
                (false, true) => {
                    wheres.push(format!("{} >= ?", field));
                    params.push(start.to_string());
                    return;
                }
                (true, true) => return,
            }
        }
    }
    add_text_filter(field, &Some(val.to_string()), wheres, params);
}

fn dicom_to_sql_like(value: &str) -> (String, bool) {
    let has_wildcard = value.contains('*') || value.contains('?');
    let pattern: String = value.chars().flat_map(|c| match c {
        '%' => vec!['\\', '%'],
        '_' => vec!['\\', '_'],
        '*' => vec!['%'],
        '?' => vec!['_'],
        other => vec![other],
    }).collect();
    (pattern, has_wildcard)
}

fn sanitize_uid(uid: &str) -> String {
    uid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.').collect()
}
