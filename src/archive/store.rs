/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! Local DICOM archive backed by SQLite + filesystem.
//!
//! All public methods are synchronous and must be called from within
//! `tokio::task::block_in_place` (or a dedicated blocking thread).

use anyhow::{anyhow, Context, Result};
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use rusqlite::Connection;
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::{Condvar, Mutex},
};
use tracing::{debug, info};

use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_COLUMNS, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_DOSE_GRID_SCALING, TAG_DOSE_SUMMATION_TYPE, TAG_DOSE_TYPE,
    TAG_IMAGE_POSITION_PATIENT, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_MODALITY,
    TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PLAN_INTENT, TAG_QUERY_RETRIEVE_LEVEL, TAG_ROWS,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_GEOMETRY, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME, TAG_RT_PLAN_TIME,
    TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER,
    TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID,
    TAG_STRUCTURE_SET_DATE, TAG_STRUCTURE_SET_LABEL, TAG_STRUCTURE_SET_NAME, TAG_STRUCTURE_SET_TIME,
    TAG_STUDY_DATE, TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
    TAG_TREATMENT_SITE,
};

// ── Schema ─────────────────────────────────────────────────────────────────────

const CREATE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS instances (
    sop_instance_uid        TEXT NOT NULL PRIMARY KEY,
    sop_class_uid           TEXT NOT NULL,
    transfer_syntax         TEXT NOT NULL,
    file_path               TEXT NOT NULL,
    study_instance_uid      TEXT NOT NULL,
    study_date              TEXT,
    study_time              TEXT,
    accession_number        TEXT,
    study_description       TEXT,
    study_id                TEXT,
    patient_name            TEXT,
    patient_id              TEXT,
    patient_birth_date      TEXT,
    patient_sex             TEXT,
    series_instance_uid     TEXT NOT NULL,
    series_number           TEXT,
    series_description      TEXT,
    modality                TEXT,
    instance_number         TEXT,
    content_date            TEXT,
    content_time            TEXT,
    image_position_patient  TEXT,
    rows                    TEXT,
    cols                    TEXT,
    dose_type               TEXT,
    dose_summation_type     TEXT,
    dose_grid_scaling       TEXT,
    structure_set_label     TEXT,
    structure_set_name      TEXT,
    structure_set_date      TEXT,
    structure_set_time      TEXT,
    rt_plan_label           TEXT,
    rt_plan_name            TEXT,
    rt_plan_date            TEXT,
    rt_plan_time            TEXT,
    rt_plan_geometry        TEXT,
    plan_intent             TEXT,
    treatment_site          TEXT
);
CREATE INDEX IF NOT EXISTS idx_study_uid   ON instances(study_instance_uid);
CREATE INDEX IF NOT EXISTS idx_series_uid  ON instances(series_instance_uid);
CREATE INDEX IF NOT EXISTS idx_patient_id  ON instances(patient_id);
CREATE INDEX IF NOT EXISTS idx_study_date  ON instances(study_date);
";

/// Run for existing databases to add new columns. Each statement is executed
/// individually; errors (e.g. "duplicate column name") are silently ignored.
const MIGRATE_ADD_COLUMNS: &[&str] = &[
    "ALTER TABLE instances ADD COLUMN content_date TEXT",
    "ALTER TABLE instances ADD COLUMN content_time TEXT",
    "ALTER TABLE instances ADD COLUMN image_position_patient TEXT",
    "ALTER TABLE instances ADD COLUMN rows TEXT",
    "ALTER TABLE instances ADD COLUMN cols TEXT",
    "ALTER TABLE instances ADD COLUMN dose_type TEXT",
    "ALTER TABLE instances ADD COLUMN dose_summation_type TEXT",
    "ALTER TABLE instances ADD COLUMN dose_grid_scaling TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_label TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_name TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_date TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_time TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_label TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_name TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_date TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_time TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_geometry TEXT",
    "ALTER TABLE instances ADD COLUMN plan_intent TEXT",
    "ALTER TABLE instances ADD COLUMN treatment_site TEXT",
];

// ── Connection pool ───────────────────────────────────────────────────────────

/// Maximum number of SQLite connections kept open simultaneously.
/// SQLite WAL mode allows this many concurrent readers; writers still
/// serialize at the SQLite level, but readers no longer block each other.
const POOL_SIZE: usize = 8;

struct PoolInner {
    idle:     VecDeque<Connection>,
    in_use:   usize,
    max_size: usize,
    db_path:  PathBuf,
}

struct ConnectionPool {
    inner: Mutex<PoolInner>,
    cond:  Condvar,
}

impl ConnectionPool {
    fn new(first_conn: Connection, db_path: PathBuf) -> Self {
        let mut idle = VecDeque::with_capacity(POOL_SIZE);
        idle.push_back(first_conn);
        Self {
            inner: Mutex::new(PoolInner { idle, in_use: 0, max_size: POOL_SIZE, db_path }),
            cond: Condvar::new(),
        }
    }

    fn get(&self) -> Result<PooledConn<'_>> {
        let mut inner = self.inner.lock().map_err(|_| anyhow!("pool mutex poisoned"))?;
        loop {
            if let Some(conn) = inner.idle.pop_front() {
                inner.in_use += 1;
                return Ok(PooledConn { conn: Some(conn), pool: self });
            }
            if inner.in_use < inner.max_size {
                let conn = open_db_connection(&inner.db_path)?;
                inner.in_use += 1;
                return Ok(PooledConn { conn: Some(conn), pool: self });
            }
            inner = self.cond.wait(inner).map_err(|_| anyhow!("pool condvar poisoned"))?;
        }
    }

    fn return_conn(&self, conn: Connection) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.idle.push_back(conn);
            inner.in_use = inner.in_use.saturating_sub(1);
        }
        self.cond.notify_one();
    }
}

struct PooledConn<'a> {
    conn: Option<Connection>,
    pool: &'a ConnectionPool,
}

impl std::ops::Deref for PooledConn<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().unwrap()
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.return_conn(conn);
        }
    }
}

fn open_db_connection(path: &PathBuf) -> Result<Connection> {
    let conn = Connection::open(path)
        .with_context(|| format!("Cannot open archive DB: {}", path.display()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .context("Failed to configure SQLite pragmas")?;
    Ok(conn)
}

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
    pub content_date: Option<String>,
    pub content_time: Option<String>,
    pub image_position_patient: Option<String>,
    pub rows: Option<String>,
    pub cols: Option<String>,
    // RT Dose
    pub dose_type: Option<String>,
    pub dose_summation_type: Option<String>,
    pub dose_grid_scaling: Option<String>,
    // RT Structure Set
    pub structure_set_label: Option<String>,
    pub structure_set_name: Option<String>,
    pub structure_set_date: Option<String>,
    pub structure_set_time: Option<String>,
    // RT Plan
    pub rt_plan_label: Option<String>,
    pub rt_plan_name: Option<String>,
    pub rt_plan_date: Option<String>,
    pub rt_plan_time: Option<String>,
    pub rt_plan_geometry: Option<String>,
    pub plan_intent: Option<String>,
    pub treatment_site: Option<String>,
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
    pub content_date: Option<String>,
    pub content_time: Option<String>,
    pub image_position_patient: Option<String>,
    pub rows: Option<String>,
    pub cols: Option<String>,
    // RT Dose
    pub dose_type: Option<String>,
    pub dose_summation_type: Option<String>,
    pub dose_grid_scaling: Option<String>,
    // RT Structure Set
    pub structure_set_label: Option<String>,
    pub structure_set_name: Option<String>,
    pub structure_set_date: Option<String>,
    pub structure_set_time: Option<String>,
    // RT Plan
    pub rt_plan_label: Option<String>,
    pub rt_plan_name: Option<String>,
    pub rt_plan_date: Option<String>,
    pub rt_plan_time: Option<String>,
    pub rt_plan_geometry: Option<String>,
    pub plan_intent: Option<String>,
    pub treatment_site: Option<String>,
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
    db: ConnectionPool,
    pub dir: PathBuf,
}

impl ArchiveStore {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Cannot create archive directory: {}", dir.display()))?;

        let db_path = dir.join("archive.db");
        let conn = open_db_connection(&db_path)?;

        conn.execute_batch(CREATE_SCHEMA_SQL)
            .context("Failed to create archive schema")?;
        for stmt in MIGRATE_ADD_COLUMNS {
            let _ = conn.execute_batch(stmt); // ignore "duplicate column" errors on existing DBs
        }

        info!(db = %db_path.display(), "Archive database opened");
        Ok(Self { db: ConnectionPool::new(conn, db_path), dir })
    }

    pub fn ping(&self) -> Result<()> {
        let conn = self.db.get()?;
        conn.query_row("SELECT 1", [], |_| Ok(()))?;
        Ok(())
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
        let conn = self.db.get()?;
        conn.execute(
            "INSERT OR REPLACE INTO instances (
                sop_instance_uid, sop_class_uid, transfer_syntax, file_path,
                study_instance_uid, study_date, study_time, accession_number,
                study_description, study_id, patient_name, patient_id,
                patient_birth_date, patient_sex, series_instance_uid,
                series_number, series_description, modality, instance_number,
                content_date, content_time, image_position_patient, rows, cols,
                dose_type, dose_summation_type, dose_grid_scaling,
                structure_set_label, structure_set_name, structure_set_date, structure_set_time,
                rt_plan_label, rt_plan_name, rt_plan_date, rt_plan_time,
                rt_plan_geometry, plan_intent, treatment_site
            ) VALUES (
                ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,
                ?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38
            )",
            rusqlite::params![
                meta.sop_instance_uid, meta.sop_class_uid, transfer_syntax, file_path_str,
                meta.study_instance_uid, meta.study_date, meta.study_time,
                meta.accession_number, meta.study_description, meta.study_id,
                meta.patient_name, meta.patient_id, meta.patient_birth_date, meta.patient_sex,
                meta.series_instance_uid, meta.series_number, meta.series_description,
                meta.modality, meta.instance_number,
                meta.content_date, meta.content_time, meta.image_position_patient,
                meta.rows, meta.cols,
                meta.dose_type, meta.dose_summation_type, meta.dose_grid_scaling,
                meta.structure_set_label, meta.structure_set_name,
                meta.structure_set_date, meta.structure_set_time,
                meta.rt_plan_label, meta.rt_plan_name, meta.rt_plan_date, meta.rt_plan_time,
                meta.rt_plan_geometry, meta.plan_intent, meta.treatment_site,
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

        let conn = self.db.get()?;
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

        let conn = self.db.get()?;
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
            "SELECT sop_instance_uid, sop_class_uid, series_instance_uid, study_instance_uid,
             instance_number, content_date, content_time, image_position_patient, rows, cols,
             dose_type, dose_summation_type, dose_grid_scaling,
             structure_set_label, structure_set_name, structure_set_date, structure_set_time,
             rt_plan_label, rt_plan_name, rt_plan_date, rt_plan_time,
             rt_plan_geometry, plan_intent, treatment_site
             FROM instances WHERE {}",
            where_str
        );

        let conn = self.db.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(InstanceRow {
                sop_instance_uid: row.get(0)?,
                sop_class_uid: row.get(1)?,
                series_instance_uid: row.get(2)?,
                study_instance_uid: row.get(3)?,
                instance_number: row.get(4)?,
                content_date: row.get(5)?,
                content_time: row.get(6)?,
                image_position_patient: row.get(7)?,
                rows: row.get(8)?,
                cols: row.get(9)?,
                dose_type: row.get(10)?,
                dose_summation_type: row.get(11)?,
                dose_grid_scaling: row.get(12)?,
                structure_set_label: row.get(13)?,
                structure_set_name: row.get(14)?,
                structure_set_date: row.get(15)?,
                structure_set_time: row.get(16)?,
                rt_plan_label: row.get(17)?,
                rt_plan_name: row.get(18)?,
                rt_plan_date: row.get(19)?,
                rt_plan_time: row.get(20)?,
                rt_plan_geometry: row.get(21)?,
                plan_intent: row.get(22)?,
                treatment_site: row.get(23)?,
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
        let conn = self.db.get()?;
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

/// Collect all tags present in a C-FIND identifier dataset.
/// These are the attributes the SCU wants returned.
pub fn requested_tags(identifier: &InMemDicomObject) -> HashSet<Tag> {
    identifier.iter().map(|e| e.header().tag).collect()
}

// ── C-FIND response dataset builders ─────────────────────────────────────────

pub fn study_row_to_cfind_dataset(row: &StudyRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    // Always include QR level and the primary UID
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_PATIENT_NAME)       { obj.put(elem_opt(TAG_PATIENT_NAME,       VR::PN, row.patient_name.as_deref())); }
    if req.contains(&TAG_PATIENT_ID)         { obj.put(elem_opt(TAG_PATIENT_ID,         VR::LO, row.patient_id.as_deref())); }
    if req.contains(&TAG_PATIENT_BIRTH_DATE) { obj.put(elem_opt(TAG_PATIENT_BIRTH_DATE, VR::DA, row.patient_birth_date.as_deref())); }
    if req.contains(&TAG_PATIENT_SEX)        { obj.put(elem_opt(TAG_PATIENT_SEX,        VR::CS, row.patient_sex.as_deref())); }
    if req.contains(&TAG_STUDY_DATE)         { obj.put(elem_opt(TAG_STUDY_DATE,         VR::DA, row.study_date.as_deref())); }
    if req.contains(&TAG_STUDY_TIME)         { obj.put(elem_opt(TAG_STUDY_TIME,         VR::TM, row.study_time.as_deref())); }
    if req.contains(&TAG_ACCESSION_NUMBER)   { obj.put(elem_opt(TAG_ACCESSION_NUMBER,   VR::SH, row.accession_number.as_deref())); }
    if req.contains(&TAG_STUDY_DESCRIPTION)  { obj.put(elem_opt(TAG_STUDY_DESCRIPTION,  VR::LO, row.study_description.as_deref())); }
    if req.contains(&TAG_STUDY_ID)           { obj.put(elem_opt(TAG_STUDY_ID,           VR::SH, row.study_id.as_deref())); }
    if req.contains(&TAG_MODALITIES_IN_STUDY) {
        let mods: Vec<String> = row.modalities_in_study
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        obj.put(DataElement::new(TAG_MODALITIES_IN_STUDY, VR::CS, PrimitiveValue::Strs(mods.into())));
    }
    Ok(obj)
}

pub fn series_row_to_cfind_dataset(row: &SeriesRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "SERIES"));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,  VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_MODALITY)           { obj.put(elem_opt(TAG_MODALITY,           VR::CS, row.modality.as_deref())); }
    if req.contains(&TAG_SERIES_DESCRIPTION) { obj.put(elem_opt(TAG_SERIES_DESCRIPTION, VR::LO, row.series_description.as_deref())); }
    if req.contains(&TAG_SERIES_NUMBER)      { obj.put(elem_opt(TAG_SERIES_NUMBER,      VR::IS, row.series_number.as_deref())); }
    Ok(obj)
}

pub fn instance_row_to_cfind_dataset(row: &InstanceRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "IMAGE"));
    obj.put(elem_opt(TAG_SOP_INSTANCE_UID,     VR::UI, Some(&row.sop_instance_uid)));
    obj.put(elem_opt(TAG_SOP_CLASS_UID,        VR::UI, Some(&row.sop_class_uid)));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,  VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_INSTANCE_NUMBER)        { obj.put(elem_opt(TAG_INSTANCE_NUMBER,        VR::IS, row.instance_number.as_deref())); }
    if req.contains(&TAG_CONTENT_DATE)           { obj.put(elem_opt(TAG_CONTENT_DATE,           VR::DA, row.content_date.as_deref())); }
    if req.contains(&TAG_CONTENT_TIME)           { obj.put(elem_opt(TAG_CONTENT_TIME,           VR::TM, row.content_time.as_deref())); }
    if req.contains(&TAG_IMAGE_POSITION_PATIENT) { obj.put(elem_opt(TAG_IMAGE_POSITION_PATIENT, VR::DS, row.image_position_patient.as_deref())); }
    if req.contains(&TAG_ROWS)                   { obj.put(elem_us_opt(TAG_ROWS,    row.rows.as_deref())); }
    if req.contains(&TAG_COLUMNS)                { obj.put(elem_us_opt(TAG_COLUMNS, row.cols.as_deref())); }
    if req.contains(&TAG_DOSE_TYPE)              { obj.put(elem_opt(TAG_DOSE_TYPE,              VR::CS, row.dose_type.as_deref())); }
    if req.contains(&TAG_DOSE_SUMMATION_TYPE)    { obj.put(elem_opt(TAG_DOSE_SUMMATION_TYPE,    VR::CS, row.dose_summation_type.as_deref())); }
    if req.contains(&TAG_DOSE_GRID_SCALING)      { obj.put(elem_opt(TAG_DOSE_GRID_SCALING,      VR::DS, row.dose_grid_scaling.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_LABEL)    { obj.put(elem_opt(TAG_STRUCTURE_SET_LABEL,    VR::SH, row.structure_set_label.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_NAME)     { obj.put(elem_opt(TAG_STRUCTURE_SET_NAME,     VR::LO, row.structure_set_name.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_DATE)     { obj.put(elem_opt(TAG_STRUCTURE_SET_DATE,     VR::DA, row.structure_set_date.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_TIME)     { obj.put(elem_opt(TAG_STRUCTURE_SET_TIME,     VR::TM, row.structure_set_time.as_deref())); }
    if req.contains(&TAG_RT_PLAN_LABEL)          { obj.put(elem_opt(TAG_RT_PLAN_LABEL,          VR::SH, row.rt_plan_label.as_deref())); }
    if req.contains(&TAG_RT_PLAN_NAME)           { obj.put(elem_opt(TAG_RT_PLAN_NAME,           VR::LO, row.rt_plan_name.as_deref())); }
    if req.contains(&TAG_RT_PLAN_DATE)           { obj.put(elem_opt(TAG_RT_PLAN_DATE,           VR::DA, row.rt_plan_date.as_deref())); }
    if req.contains(&TAG_RT_PLAN_TIME)           { obj.put(elem_opt(TAG_RT_PLAN_TIME,           VR::TM, row.rt_plan_time.as_deref())); }
    if req.contains(&TAG_RT_PLAN_GEOMETRY)       { obj.put(elem_opt(TAG_RT_PLAN_GEOMETRY,       VR::CS, row.rt_plan_geometry.as_deref())); }
    if req.contains(&TAG_PLAN_INTENT)            { obj.put(elem_opt(TAG_PLAN_INTENT,            VR::CS, row.plan_intent.as_deref())); }
    if req.contains(&TAG_TREATMENT_SITE)         { obj.put(elem_opt(TAG_TREATMENT_SITE,         VR::LO, row.treatment_site.as_deref())); }
    Ok(obj)
}

// ── Metadata extraction ───────────────────────────────────────────────────────

pub fn extract_instance_metadata(obj: &InMemDicomObject) -> Result<InstanceMetadata> {
    Ok(InstanceMetadata {
        sop_class_uid:           required_str(obj, TAG_SOP_CLASS_UID,       "SOPClassUID")?,
        sop_instance_uid:        required_str(obj, TAG_SOP_INSTANCE_UID,    "SOPInstanceUID")?,
        study_instance_uid:      required_str(obj, TAG_STUDY_INSTANCE_UID,  "StudyInstanceUID")?,
        series_instance_uid:     required_str(obj, TAG_SERIES_INSTANCE_UID, "SeriesInstanceUID")?,
        patient_name:            optional_str(obj, TAG_PATIENT_NAME),
        patient_id:              optional_str(obj, TAG_PATIENT_ID),
        patient_birth_date:      optional_str(obj, TAG_PATIENT_BIRTH_DATE),
        patient_sex:             optional_str(obj, TAG_PATIENT_SEX),
        study_date:              optional_str(obj, TAG_STUDY_DATE),
        study_time:              optional_str(obj, TAG_STUDY_TIME),
        accession_number:        optional_str(obj, TAG_ACCESSION_NUMBER),
        study_description:       optional_str(obj, TAG_STUDY_DESCRIPTION),
        study_id:                optional_str(obj, TAG_STUDY_ID),
        series_number:           optional_str(obj, TAG_SERIES_NUMBER),
        series_description:      optional_str(obj, TAG_SERIES_DESCRIPTION),
        modality:                optional_str(obj, TAG_MODALITY),
        instance_number:         optional_str(obj, TAG_INSTANCE_NUMBER),
        content_date:            optional_str(obj, TAG_CONTENT_DATE),
        content_time:            optional_str(obj, TAG_CONTENT_TIME),
        image_position_patient:  optional_str(obj, TAG_IMAGE_POSITION_PATIENT),
        rows:                    optional_str(obj, TAG_ROWS),
        cols:                    optional_str(obj, TAG_COLUMNS),
        dose_type:               optional_str(obj, TAG_DOSE_TYPE),
        dose_summation_type:     optional_str(obj, TAG_DOSE_SUMMATION_TYPE),
        dose_grid_scaling:       optional_str(obj, TAG_DOSE_GRID_SCALING),
        structure_set_label:     optional_str(obj, TAG_STRUCTURE_SET_LABEL),
        structure_set_name:      optional_str(obj, TAG_STRUCTURE_SET_NAME),
        structure_set_date:      optional_str(obj, TAG_STRUCTURE_SET_DATE),
        structure_set_time:      optional_str(obj, TAG_STRUCTURE_SET_TIME),
        rt_plan_label:           optional_str(obj, TAG_RT_PLAN_LABEL),
        rt_plan_name:            optional_str(obj, TAG_RT_PLAN_NAME),
        rt_plan_date:            optional_str(obj, TAG_RT_PLAN_DATE),
        rt_plan_time:            optional_str(obj, TAG_RT_PLAN_TIME),
        rt_plan_geometry:        optional_str(obj, TAG_RT_PLAN_GEOMETRY),
        plan_intent:             optional_str(obj, TAG_PLAN_INTENT),
        treatment_site:          optional_str(obj, TAG_TREATMENT_SITE),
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

/// Build a US element from an optional stored string (e.g. "512").
/// Uses PrimitiveValue::U16 so the encoder writes exactly 2 bytes.
fn elem_us_opt(tag: Tag, value: Option<&str>) -> DataElement<InMemDicomObject> {
    match value.and_then(|s| s.trim().parse::<u16>().ok()) {
        Some(v) => DataElement::new(tag, VR::US, PrimitiveValue::from(v)),
        None    => DataElement::new(tag, VR::US, PrimitiveValue::Empty),
    }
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

    if val.contains('-') && val.chars().all(|c| c.is_ascii_digit() || c == '-')
        && let Some((start, end)) = val.split_once('-') {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dimse::scp::mapping::{
        TAG_CONTENT_DATE, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_PATIENT_ID,
        TAG_PATIENT_NAME, TAG_SERIES_INSTANCE_UID, TAG_STUDY_DATE, TAG_STUDY_INSTANCE_UID,
    };
    use dicom_core::VR;
    use dicom_object::InMemDicomObject;
    use std::collections::HashSet;
    use tempfile::TempDir;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn open_temp() -> (ArchiveStore, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
        (store, dir)
    }

    fn no_filters() -> CfindFilters {
        CfindFilters {
            patient_name: None, patient_id: None, patient_birth_date: None,
            patient_sex: None, study_date: None, study_time: None,
            accession_number: None, study_description: None, study_id: None,
            study_instance_uid: None, modality: None, series_description: None,
            series_instance_uid: None, series_number: None,
            sop_class_uid: None, sop_instance_uid: None, instance_number: None,
        }
    }

    fn minimal_meta(sop_uid: &str, sop_class: &str, study_uid: &str, series_uid: &str) -> InstanceMetadata {
        InstanceMetadata {
            sop_instance_uid:      sop_uid.into(),
            sop_class_uid:         sop_class.into(),
            study_instance_uid:    study_uid.into(),
            series_instance_uid:   series_uid.into(),
            patient_name: None, patient_id: None, patient_birth_date: None, patient_sex: None,
            study_date: None, study_time: None, accession_number: None,
            study_description: None, study_id: None, series_number: None,
            series_description: None, modality: None, instance_number: None,
            content_date: None, content_time: None, image_position_patient: None,
            rows: None, cols: None, dose_type: None, dose_summation_type: None,
            dose_grid_scaling: None, structure_set_label: None, structure_set_name: None,
            structure_set_date: None, structure_set_time: None, rt_plan_label: None,
            rt_plan_name: None, rt_plan_date: None, rt_plan_time: None,
            rt_plan_geometry: None, plan_intent: None, treatment_site: None,
        }
    }

    fn minimal_instance_row(sop_uid: &str, sop_class: &str, study_uid: &str, series_uid: &str) -> InstanceRow {
        InstanceRow {
            sop_instance_uid: sop_uid.into(), sop_class_uid: sop_class.into(),
            study_instance_uid: study_uid.into(), series_instance_uid: series_uid.into(),
            instance_number: None, content_date: None, content_time: None,
            image_position_patient: None, rows: None, cols: None,
            dose_type: None, dose_summation_type: None, dose_grid_scaling: None,
            structure_set_label: None, structure_set_name: None,
            structure_set_date: None, structure_set_time: None,
            rt_plan_label: None, rt_plan_name: None, rt_plan_date: None,
            rt_plan_time: None, rt_plan_geometry: None, plan_intent: None, treatment_site: None,
        }
    }

    // ── open / ping ───────────────────────────────────────────────────────────

    #[test]
    fn open_creates_db_file_and_ping_succeeds() {
        let dir = TempDir::new().unwrap();
        let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
        assert!(dir.path().join("archive.db").exists());
        assert!(store.ping().is_ok());
    }

    // ── store_instance ────────────────────────────────────────────────────────

    #[test]
    fn store_writes_file_and_db_row() {
        let (store, _dir) = open_temp();
        let meta = minimal_meta("sop.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.1");
        store.store_instance(b"fake", "1.2.840.10008.1.2.1", &meta).unwrap();

        let instances = store.get_instances_for_study("study.1").unwrap();
        assert_eq!(instances.len(), 1);
        assert!(instances[0].file_path.exists());

        let studies = store.find_studies(&no_filters()).unwrap();
        assert_eq!(studies.len(), 1);
        assert_eq!(studies[0].study_instance_uid, "study.1");
    }

    #[test]
    fn store_upserts_on_duplicate_sop_uid() {
        let (store, _dir) = open_temp();
        let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
        store.store_instance(b"v1", "1.2.840.10008.1.2.1", &meta).unwrap();
        store.store_instance(b"v2", "1.2.840.10008.1.2.1", &meta).unwrap();

        let studies = store.find_studies(&no_filters()).unwrap();
        assert_eq!(studies.len(), 1, "upsert must not create duplicate study row");

        let instances = store.get_instance("sop.1").unwrap();
        assert_eq!(instances.len(), 1, "upsert must not create duplicate instance row");
    }

    // ── find_studies ──────────────────────────────────────────────────────────

    #[test]
    fn find_studies_no_filter_returns_all() {
        let (store, _dir) = open_temp();
        for i in 1u8..=3 {
            store.store_instance(
                b"x", "1.2.840.10008.1.2.1",
                &minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("series.{i}")),
            ).unwrap();
        }
        assert_eq!(store.find_studies(&no_filters()).unwrap().len(), 3);
    }

    #[test]
    fn find_studies_patient_id_exact_match() {
        let (store, _dir) = open_temp();
        let mut m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
        m1.patient_id = Some("P001".into());
        let mut m2 = minimal_meta("sop.2", "1.2.3", "study.2", "series.2");
        m2.patient_id = Some("P002".into());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

        let rows = store.find_studies(&CfindFilters { patient_id: Some("P001".into()), ..no_filters() }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].study_instance_uid, "study.1");
    }

    #[test]
    fn find_studies_patient_name_wildcard() {
        let (store, _dir) = open_temp();
        let mut m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
        m1.patient_name = Some("Jones^Alice".into());
        let mut m2 = minimal_meta("sop.2", "1.2.3", "study.2", "series.2");
        m2.patient_name = Some("Smith^Bob".into());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

        let rows = store.find_studies(&CfindFilters {
            patient_name: Some("*Jones*".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].study_instance_uid, "study.1");
    }

    #[test]
    fn find_studies_date_range_inclusive() {
        let (store, _dir) = open_temp();
        for (i, date) in ["20240101", "20240601", "20241231"].iter().enumerate() {
            let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
            m.study_date = Some(date.to_string());
            store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
        }
        let rows = store.find_studies(&CfindFilters {
            study_date: Some("20240101-20240601".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn find_studies_date_open_end() {
        let (store, _dir) = open_temp();
        for (i, date) in ["20240101", "20241231"].iter().enumerate() {
            let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
            m.study_date = Some(date.to_string());
            store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
        }
        // "20240601-" means study_date >= 20240601
        let rows = store.find_studies(&CfindFilters {
            study_date: Some("20240601-".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].study_date.as_deref(), Some("20241231"));
    }

    #[test]
    fn find_studies_date_open_start() {
        let (store, _dir) = open_temp();
        for (i, date) in ["20240101", "20241231"].iter().enumerate() {
            let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
            m.study_date = Some(date.to_string());
            store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
        }
        // "-20240601" means study_date <= 20240601
        let rows = store.find_studies(&CfindFilters {
            study_date: Some("-20240601".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].study_date.as_deref(), Some("20240101"));
    }

    // ── find_series ───────────────────────────────────────────────────────────

    #[test]
    fn find_series_by_study_uid() {
        let (store, _dir) = open_temp();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.1", "series.B")).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.3", "1.2.3", "study.2", "series.C")).unwrap();

        let rows = store.find_series(&CfindFilters {
            study_instance_uid: Some("study.1".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 2);
        let uids: HashSet<_> = rows.iter().map(|r| r.series_instance_uid.as_str()).collect();
        assert!(uids.contains("series.A") && uids.contains("series.B"));
    }

    // ── find_instances ────────────────────────────────────────────────────────

    #[test]
    fn find_instances_by_series_uid() {
        let (store, _dir) = open_temp();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.1", "series.B")).unwrap();

        let rows = store.find_instances(&CfindFilters {
            series_instance_uid: Some("series.A".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sop_instance_uid, "sop.1");
    }

    #[test]
    fn find_instances_by_sop_class() {
        let (store, _dir) = open_temp();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "CT.CLASS", "study.1", "series.1")).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "MR.CLASS", "study.1", "series.1")).unwrap();

        let rows = store.find_instances(&CfindFilters {
            sop_class_uid: Some("CT.CLASS".into()), ..no_filters()
        }).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sop_instance_uid, "sop.1");
    }

    // ── retrieval ─────────────────────────────────────────────────────────────

    #[test]
    fn get_instances_for_study_returns_existing_file_paths() {
        let (store, _dir) = open_temp();
        store.store_instance(b"d1", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.X", "series.1")).unwrap();
        store.store_instance(b"d2", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.X", "series.2")).unwrap();

        let instances = store.get_instances_for_study("study.X").unwrap();
        assert_eq!(instances.len(), 2);
        for inst in &instances {
            assert!(inst.file_path.exists(), "file missing: {:?}", inst.file_path);
        }
    }

    #[test]
    fn get_instances_for_series() {
        let (store, _dir) = open_temp();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.X", "series.A")).unwrap();
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.X", "series.B")).unwrap();

        let instances = store.get_instances_for_series("series.A").unwrap();
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].sop_instance_uid, "sop.1");
    }

    #[test]
    fn get_instance_by_sop_uid() {
        let (store, _dir) = open_temp();
        store.store_instance(b"abc", "1.2.840.10008.1.2.1", &minimal_meta("sop.42", "1.2.3", "study.1", "series.1")).unwrap();

        let instances = store.get_instance("sop.42").unwrap();
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].sop_class_uid, "1.2.3");
        assert_eq!(instances[0].transfer_syntax, "1.2.840.10008.1.2.1");
    }

    #[test]
    fn get_instance_unknown_uid_returns_empty() {
        let (store, _dir) = open_temp();
        assert!(store.get_instance("no-such-uid").unwrap().is_empty());
    }

    // ── cfind_to_archive_filters ──────────────────────────────────────────────

    #[test]
    fn cfind_filters_extracted_from_dicom_object() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(elem_str(TAG_PATIENT_ID, VR::LO, "P001"));
        obj.put(elem_str(TAG_STUDY_DATE, VR::DA, "20240101"));
        obj.put(elem_str(TAG_STUDY_INSTANCE_UID, VR::UI, "study.uid.1"));
        let f = cfind_to_archive_filters(&obj);
        assert_eq!(f.patient_id, Some("P001".into()));
        assert_eq!(f.study_date, Some("20240101".into()));
        assert_eq!(f.study_instance_uid, Some("study.uid.1".into()));
    }

    #[test]
    fn cfind_filters_empty_string_becomes_none() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(elem_str(TAG_PATIENT_NAME, VR::PN, ""));
        assert_eq!(cfind_to_archive_filters(&obj).patient_name, None);
    }

    #[test]
    fn cfind_filters_wildcard_star_becomes_none() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(elem_str(TAG_PATIENT_NAME, VR::PN, "*"));
        assert_eq!(cfind_to_archive_filters(&obj).patient_name, None);
    }

    // ── dataset builders ──────────────────────────────────────────────────────

    #[test]
    fn instance_row_to_cfind_dataset_sparse_response() {
        let mut row = minimal_instance_row("sop.1", "1.2.3", "study.1", "series.1");
        row.instance_number = Some("5".into());
        row.content_date    = Some("20240101".into());

        // request only instance_number — content_date must be absent
        let req: HashSet<_> = HashSet::from([TAG_INSTANCE_NUMBER]);
        let obj = instance_row_to_cfind_dataset(&row, &req).unwrap();
        assert!(obj.element(TAG_INSTANCE_NUMBER).is_ok());
        assert!(obj.element(TAG_CONTENT_DATE).is_err());
    }

    #[test]
    fn study_row_to_cfind_dataset_includes_modalities() {
        let row = StudyRow {
            study_instance_uid: "study.1".into(),
            modalities_in_study: Some("CT,MR".into()),
            patient_name: None, patient_id: None, patient_birth_date: None,
            patient_sex: None, study_date: None, study_time: None,
            accession_number: None, study_description: None, study_id: None,
        };
        let req: HashSet<_> = HashSet::from([TAG_MODALITIES_IN_STUDY]);
        let obj = study_row_to_cfind_dataset(&row, &req).unwrap();
        let val = obj.element(TAG_MODALITIES_IN_STUDY).unwrap()
            .value().to_str().expect("modalities should be a string value");
        assert!(val.contains("CT"), "CT missing in {val:?}");
        assert!(val.contains("MR"), "MR missing in {val:?}");
    }

    #[test]
    fn series_row_to_cfind_dataset_includes_study_uid() {
        let row = SeriesRow {
            series_instance_uid: "series.1".into(),
            study_instance_uid:  "study.1".into(),
            modality: Some("CT".into()),
            series_description: None, series_number: None,
        };
        let obj = series_row_to_cfind_dataset(&row, &HashSet::new()).unwrap();
        // study_instance_uid is always included
        let val = obj.element(TAG_STUDY_INSTANCE_UID).unwrap()
            .value().to_str().unwrap();
        assert_eq!(val.as_ref(), "study.1");
        // series_instance_uid same
        let val2 = obj.element(TAG_SERIES_INSTANCE_UID).unwrap()
            .value().to_str().unwrap();
        assert_eq!(val2.as_ref(), "series.1");
    }

    // ── dicom_to_sql_like ─────────────────────────────────────────────────────

    #[test]
    fn sql_like_star_becomes_percent() {
        let (p, is_like) = dicom_to_sql_like("*Jones*");
        assert_eq!(p, "%Jones%");
        assert!(is_like);
    }

    #[test]
    fn sql_like_question_becomes_underscore() {
        let (p, is_like) = dicom_to_sql_like("J?nes");
        assert_eq!(p, "J_nes");
        assert!(is_like);
    }

    #[test]
    fn sql_like_no_wildcard_is_exact() {
        let (p, is_like) = dicom_to_sql_like("Jones");
        assert_eq!(p, "Jones");
        assert!(!is_like);
    }

    #[test]
    fn sql_like_percent_is_escaped() {
        let (p, _) = dicom_to_sql_like("50%");
        assert_eq!(p, r"50\%");
    }

    // ── sanitize_uid ──────────────────────────────────────────────────────────

    #[test]
    fn sanitize_uid_keeps_alphanumeric_and_dots() {
        assert_eq!(sanitize_uid("1.2.3.4"), "1.2.3.4");
    }

    #[test]
    fn sanitize_uid_removes_special_chars() {
        assert_eq!(sanitize_uid("1.2/3\\4 5"), "1.2345");
    }
}
