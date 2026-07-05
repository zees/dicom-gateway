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
use dicom_object::meta::{FileMetaTable, FileMetaTableBuilder};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::{EXPLICIT_VR_LITTLE_ENDIAN, IMPLICIT_VR_LITTLE_ENDIAN};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use rusqlite::Connection;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Cursor,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};
use tracing::{debug, info, warn};

use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_COLUMNS, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_DOSE_GRID_SCALING, TAG_DOSE_SUMMATION_TYPE, TAG_DOSE_TYPE,
    TAG_IMAGE_POSITION_PATIENT, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_MODALITY,
    TAG_NUM_SERIES_INSTANCES,
    TAG_PATIENT_AGE, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PLAN_INTENT, TAG_QUERY_RETRIEVE_LEVEL, TAG_ROWS,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_GEOMETRY, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME, TAG_RT_PLAN_TIME,
    TAG_SERIES_DATE, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER, TAG_SERIES_TIME,
    TAG_SPECIFIC_CHAR_SET,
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
    patient_age             TEXT,
    series_instance_uid     TEXT NOT NULL,
    series_number           TEXT,
    series_description      TEXT,
    series_date             TEXT,
    series_time             TEXT,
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

const CREATE_SUBSCRIPTIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS fhir_subscriptions (
    id            TEXT NOT NULL PRIMARY KEY,
    status        TEXT NOT NULL DEFAULT 'requested',
    criteria      TEXT NOT NULL,
    reason        TEXT NOT NULL DEFAULT '',
    endpoint      TEXT NOT NULL,
    payload_type  TEXT NOT NULL DEFAULT 'application/fhir+json',
    headers       TEXT NOT NULL DEFAULT '[]',
    created_at    INTEGER NOT NULL,
    error_message TEXT
);
";

/// Run for existing databases to add new columns. Each statement is executed
/// individually; errors (e.g. "duplicate column name") are silently ignored.
const MIGRATE_ADD_COLUMNS: &[&str] = &[
    "ALTER TABLE instances ADD COLUMN patient_age TEXT",
    "ALTER TABLE instances ADD COLUMN series_date TEXT",
    "ALTER TABLE instances ADD COLUMN series_time TEXT",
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
    pub patient_age: Option<String>,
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
    pub series_date: Option<String>,
    pub series_time: Option<String>,
    pub number_of_series_related_instances: i64,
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
    pub patient_age: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub series_number: Option<String>,
    pub series_description: Option<String>,
    pub series_date: Option<String>,
    pub series_time: Option<String>,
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

#[derive(Default)]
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
    pub series_date: Option<String>,
    pub series_time: Option<String>,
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
        conn.execute_batch(CREATE_SUBSCRIPTIONS_SQL)
            .context("Failed to create subscriptions schema")?;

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
        // Persist as a self-describing Part-10 file (preamble + File Meta +
        // dataset) so the transfer syntax lives on disk and the file is readable
        // by any DICOM tool. The dataset bytes are copied verbatim — no re-encode.
        let part10 = wrap_part10(raw_bytes, transfer_syntax, &meta.sop_class_uid, &meta.sop_instance_uid)?;
        std::fs::write(&file_path, &part10)
            .with_context(|| format!("Cannot write DICOM file: {}", file_path.display()))?;
        debug!(path = %file_path.display(), "DICOM file written");

        let file_path_str = file_path.to_string_lossy().to_string();
        self.insert_row(&file_path_str, transfer_syntax, meta)?;

        info!(sop_instance = %meta.sop_instance_uid, study = %meta.study_instance_uid,
              "Instance stored in archive");
        Ok(())
    }

    /// Insert (or replace) a single instance row pointing at `file_path`. Unlike
    /// [`store_instance`](Self::store_instance) this performs no filesystem write —
    /// it is used both by `store_instance` (after it writes the file) and by the
    /// startup reconcile, which indexes files already on disk.
    fn insert_row(&self, file_path: &str, transfer_syntax: &str, meta: &InstanceMetadata) -> Result<()> {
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
                rt_plan_geometry, plan_intent, treatment_site,
                series_date, series_time, patient_age
            ) VALUES (
                ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,
                ?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,
                ?39,?40,?41
            )",
            rusqlite::params![
                meta.sop_instance_uid, meta.sop_class_uid, transfer_syntax, file_path,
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
                meta.series_date, meta.series_time, meta.patient_age,
            ],
        ).context("Failed to insert instance into archive DB")?;
        Ok(())
    }

    /// Delete the row for a single SOP Instance UID. Used by the reconcile prune
    /// pass when a file has disappeared from disk.
    fn delete_instance(&self, sop_instance_uid: &str) -> Result<()> {
        let conn = self.db.get()?;
        conn.execute(
            "DELETE FROM instances WHERE sop_instance_uid = ?1",
            rusqlite::params![sop_instance_uid],
        )?;
        Ok(())
    }

    // ── Startup reconcile ────────────────────────────────────────────────────

    /// Reconcile the `instances` table against the `.dcm` files on disk.
    ///
    /// Two-way sync used at startup so a lost, empty, or stale database is
    /// rebuilt from whatever this broker previously wrote to `self.dir`:
    /// * files present on disk but missing from the DB are indexed (added);
    /// * DB rows whose file has disappeared are pruned.
    ///
    /// Files are stored as bare datasets (no Part-10 meta), so the transfer
    /// syntax is not recorded in the file; it is inferred (Explicit vs Implicit
    /// VR LE) — see [`decode_bare_dataset`]. Per-file failures are logged and
    /// counted in [`ReconcileStats::errors`] without aborting the scan.
    pub fn reconcile_with_filesystem(&self) -> Result<ReconcileStats> {
        let mut stats = ReconcileStats::default();

        // 1. Snapshot the current index: sop_uid -> file_path, plus the set of
        //    already-indexed paths (so unchanged files are skipped without decoding).
        let indexed: HashMap<String, String> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare("SELECT sop_instance_uid, file_path FROM instances")?;
            let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
            rows.collect::<Result<HashMap<_, _>, _>>()?
        };
        let indexed_paths: HashSet<&str> = indexed.values().map(String::as_str).collect();

        // 2. Prune: any indexed row whose file no longer exists on disk.
        for (sop_uid, file_path) in &indexed {
            if !Path::new(file_path).exists() {
                self.delete_instance(sop_uid)?;
                debug!(sop_instance = %sop_uid, path = %file_path, "Pruned missing archive file");
                stats.pruned += 1;
            }
        }

        // 3. Add: any *.dcm on disk not already indexed by path.
        for file_path in walk_dcm_files(&self.dir) {
            let path_str = file_path.to_string_lossy();
            if indexed_paths.contains(path_str.as_ref()) {
                continue; // already indexed and its file exists — nothing to do
            }
            match self.index_existing_file(&file_path) {
                Ok(()) => stats.added += 1,
                Err(e) => {
                    warn!(path = %file_path.display(), error = %e, "Failed to index archive file");
                    stats.errors += 1;
                }
            }
        }

        info!(added = stats.added, pruned = stats.pruned, errors = stats.errors,
              dir = %self.dir.display(), "Archive reconcile complete");
        Ok(stats)
    }

    /// Read a stored `.dcm` file, determine its transfer syntax, extract its
    /// metadata, and insert a DB row pointing at the existing path (no rewrite).
    /// Handles both current Part-10 files (TS read from the File Meta group) and
    /// legacy bare-dataset files (TS inferred).
    fn index_existing_file(&self, path: &Path) -> Result<()> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
        let (obj, ts) = decode_stored_dataset(&bytes)?;
        let meta = extract_instance_metadata(&obj)?;
        self.insert_row(&path.to_string_lossy(), &ts, &meta)?;
        debug!(path = %path.display(), ts = %ts, "Indexed existing archive file");
        Ok(())
    }

    /// Fold the write-ahead log into the main database file and truncate it,
    /// leaving the archive in a clean, fully-durable state at shutdown. The DB
    /// runs in WAL mode, and nothing closes the pooled connections on some exit
    /// paths (config-change `exec()`/`exit()`, or a detached blocking task), so
    /// SQLite may never delete the `-wal`/`-shm` files on its own. A `TRUNCATE`
    /// checkpoint here guarantees all committed data lands in the `.db` file and
    /// the WAL is emptied. Best-effort: a partial checkpoint (e.g. a reader still
    /// active) is logged, not treated as a fatal error.
    pub fn checkpoint(&self) {
        match self.db.get() {
            Ok(conn) => match conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
                Ok(()) => debug!("Archive WAL checkpointed (TRUNCATE) on shutdown"),
                Err(e) => warn!(error = %e, "Archive WAL checkpoint on shutdown failed"),
            },
            Err(e) => warn!(error = %e, "Could not acquire connection for shutdown checkpoint"),
        }
    }

    // ── C-FIND queries ─────────────────────────────────────────────────────────

    pub fn find_studies(&self, f: &CfindFilters) -> Result<Vec<StudyRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("patient_name", &f.patient_name, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);
        add_text_filter("patient_birth_date", &f.patient_birth_date, &mut wheres, &mut params);
        add_text_filter("patient_sex", &f.patient_sex, &mut wheres, &mut params);
        add_range_filter("study_date", &f.study_date, &mut wheres, &mut params);
        add_range_filter("study_time", &f.study_time, &mut wheres, &mut params);
        add_text_filter("accession_number", &f.accession_number, &mut wheres, &mut params);
        add_text_filter("study_description", &f.study_description, &mut wheres, &mut params);
        add_text_filter("study_id", &f.study_id, &mut wheres, &mut params);
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("modality", &f.modality, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        // Bare columns under GROUP BY yield an arbitrary row's value in SQLite, which
        // drops study-level attributes when some instances in the study omit them.
        // MAX() ignores NULLs, so any populated value wins for the group.
        let sql = format!(
            "SELECT study_instance_uid,
             MAX(patient_name), MAX(patient_id), MAX(patient_birth_date), MAX(patient_sex),
             MAX(study_date), MAX(study_time), MAX(accession_number),
             MAX(study_description), MAX(study_id),
             GROUP_CONCAT(DISTINCT modality) AS modalities_in_study,
             MAX(patient_age)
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
                patient_age: row.get(11)?,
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
        add_range_filter("series_date", &f.series_date, &mut wheres, &mut params);
        add_range_filter("series_time", &f.series_time, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        // Group by series and aggregate the rest: DISTINCT would emit duplicate rows
        // for one series when its instances disagree (e.g. some carry a description,
        // some don't). MAX() de-dups and fills each field from any instance that has it.
        let sql = format!(
            "SELECT series_instance_uid,
             MAX(study_instance_uid), MAX(modality),
             MAX(series_description), MAX(series_number),
             MAX(series_date), MAX(series_time), COUNT(*)
             FROM instances WHERE {} GROUP BY series_instance_uid",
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
                series_date: row.get(5)?,
                series_time: row.get(6)?,
                number_of_series_related_instances: row.get(7)?,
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
        series_date:        tag_filter_value(identifier, TAG_SERIES_DATE),
        series_time:        tag_filter_value(identifier, TAG_SERIES_TIME),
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

/// Ensure a response dataset that carries non-ASCII text declares UTF-8 via
/// SpecificCharacterSet (0008,0005). Our archived strings are stored as UTF-8
/// (dicom-rs decodes on ingest per the source charset), so without this the
/// encoder would fall back to the default repertoire and mangle names like
/// "Müller" or "山田". Pure-ASCII datasets are left in the default repertoire
/// for maximum SCU compatibility. The element sorts to the front of the dataset,
/// so the stateful encoder switches to UTF-8 before writing any PN/LO value.
fn declare_charset_if_non_ascii(obj: &mut InMemDicomObject) {
    let has_non_ascii = obj.iter().any(|e| {
        e.value().to_str().map(|s| !s.is_ascii()).unwrap_or(false)
    });
    if has_non_ascii {
        obj.put(elem_str(TAG_SPECIFIC_CHAR_SET, VR::CS, "ISO_IR 192"));
    }
}


pub fn study_row_to_cfind_dataset(row: &StudyRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    // Always include QR level and the primary UID
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_PATIENT_NAME)       { obj.put(elem_opt(TAG_PATIENT_NAME,       VR::PN, row.patient_name.as_deref())); }
    if req.contains(&TAG_PATIENT_ID)         { obj.put(elem_opt(TAG_PATIENT_ID,         VR::LO, row.patient_id.as_deref())); }
    if req.contains(&TAG_PATIENT_BIRTH_DATE) { obj.put(elem_opt(TAG_PATIENT_BIRTH_DATE, VR::DA, row.patient_birth_date.as_deref())); }
    if req.contains(&TAG_PATIENT_SEX)        { obj.put(elem_opt(TAG_PATIENT_SEX,        VR::CS, row.patient_sex.as_deref())); }
    if req.contains(&TAG_PATIENT_AGE) {
        // Prefer a stored PatientAge; otherwise derive it from birth date and study date.
        let age = row.patient_age.clone()
            .or_else(|| compute_patient_age(row.patient_birth_date.as_deref(), row.study_date.as_deref()));
        obj.put(elem_opt(TAG_PATIENT_AGE, VR::AS, age.as_deref()));
    }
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
    declare_charset_if_non_ascii(&mut obj);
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
    if req.contains(&TAG_SERIES_DATE)        { obj.put(elem_opt(TAG_SERIES_DATE,        VR::DA, row.series_date.as_deref())); }
    if req.contains(&TAG_SERIES_TIME)        { obj.put(elem_opt(TAG_SERIES_TIME,        VR::TM, row.series_time.as_deref())); }
    if req.contains(&TAG_NUM_SERIES_INSTANCES) {
        obj.put(elem_str(TAG_NUM_SERIES_INSTANCES, VR::IS, &row.number_of_series_related_instances.to_string()));
    }
    declare_charset_if_non_ascii(&mut obj);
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
    declare_charset_if_non_ascii(&mut obj);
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
        patient_age:             optional_str(obj, TAG_PATIENT_AGE),
        study_date:              optional_str(obj, TAG_STUDY_DATE),
        study_time:              optional_str(obj, TAG_STUDY_TIME),
        accession_number:        optional_str(obj, TAG_ACCESSION_NUMBER),
        study_description:       optional_str(obj, TAG_STUDY_DESCRIPTION),
        study_id:                optional_str(obj, TAG_STUDY_ID),
        series_number:           optional_str(obj, TAG_SERIES_NUMBER),
        series_description:      optional_str(obj, TAG_SERIES_DESCRIPTION),
        series_date:             optional_str(obj, TAG_SERIES_DATE),
        series_time:             optional_str(obj, TAG_SERIES_TIME),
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

/// Derive a DICOM PatientAge (VR AS, `nnnY`) from a birth date and reference
/// date, both DICOM DA (`YYYYMMDD`). Returns `None` if either is missing or
/// unparseable, or the computed age is out of the 0–999 year range.
fn compute_patient_age(birth_date: Option<&str>, ref_date: Option<&str>) -> Option<String> {
    use chrono::{Datelike, NaiveDate};
    let parse = |s: &str| NaiveDate::parse_from_str(s.trim(), "%Y%m%d").ok();
    let birth = birth_date.and_then(parse)?;
    let refd = ref_date.and_then(parse)?;
    let mut years = refd.year() - birth.year();
    if (refd.month(), refd.day()) < (birth.month(), birth.day()) {
        years -= 1; // birthday not yet reached in the reference year
    }
    if (0..=999).contains(&years) { Some(format!("{years:03}Y")) } else { None }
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

// Range matching for DICOM DA (YYYYMMDD) and TM (HHMMSS) values. Both are
// zero-padded and lexicographically ordered, so SQL BETWEEN/<=/>= work directly.
// Non-range values fall through to the LIKE/exact text matcher.
fn add_range_filter(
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

// ── Startup reconcile helpers ─────────────────────────────────────────────────

/// Result of a [`ArchiveStore::reconcile_with_filesystem`] pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileStats {
    /// Files found on disk and newly indexed in the DB.
    pub added: usize,
    /// DB rows removed because their file no longer exists.
    pub pruned: usize,
    /// Files that could not be read/decoded (logged, scan continued).
    pub errors: usize,
}

/// Wrap a bare dataset (already encoded in `transfer_syntax`) into a Part-10
/// byte stream: 128-byte preamble + `DICM` + File Meta group + the dataset
/// copied verbatim. No re-encoding of the dataset occurs, so the exact stored
/// bytes (including any encapsulated pixel data) are preserved.
fn wrap_part10(
    dataset: &[u8],
    transfer_syntax: &str,
    sop_class_uid: &str,
    sop_instance_uid: &str,
) -> Result<Vec<u8>> {
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(sop_class_uid)
        .media_storage_sop_instance_uid(sop_instance_uid)
        .transfer_syntax(transfer_syntax)
        .build()
        .context("Failed to build DICOM File Meta")?;
    let mut out = Vec::with_capacity(132 + dataset.len() + 64);
    out.extend_from_slice(&[0u8; 128]); // preamble
    out.extend_from_slice(b"DICM");
    meta.write(&mut out).context("Failed to write DICOM File Meta")?;
    out.extend_from_slice(dataset);
    Ok(out)
}

/// If `bytes` is a Part-10 stream (128-byte preamble + `DICM` + File Meta
/// group), parse the header and return `(transfer_syntax_uid, dataset_offset)`.
/// Returns `None` for a legacy bare dataset (no preamble/`DICM`), so files
/// written before the Part-10 switch are handled transparently.
fn parse_part10_header(bytes: &[u8]) -> Option<(String, usize)> {
    if bytes.len() < 132 || &bytes[128..132] != b"DICM" {
        return None;
    }
    // `FileMetaTable::from_reader` expects the reader positioned at `DICM`.
    let mut cursor = Cursor::new(&bytes[128..]);
    let meta = FileMetaTable::from_reader(&mut cursor).ok()?;
    Some((meta.transfer_syntax().to_string(), 128 + cursor.position() as usize))
}

/// Read a stored archive file and return just the bare dataset bytes (the
/// in-message representation the retrieval paths expect). Part-10 files are
/// unwrapped; legacy bare files are returned unchanged.
pub fn read_instance_bytes(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
    Ok(match parse_part10_header(&bytes) {
        Some((_, offset)) => bytes[offset..].to_vec(),
        None => bytes,
    })
}

/// Decode a stored archive file into an object plus its transfer syntax UID,
/// used by the reconcile indexer. For Part-10 files the transfer syntax is read
/// authoritatively from the File Meta group; for legacy bare files it is
/// inferred via [`decode_bare_dataset`].
fn decode_stored_dataset(bytes: &[u8]) -> Result<(InMemDicomObject, String)> {
    match parse_part10_header(bytes) {
        Some((ts_uid, offset)) => {
            let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
            let ts_obj = TransferSyntaxRegistry.get(&ts_uid).unwrap_or(&fallback);
            let obj = InMemDicomObject::read_dataset_with_ts(Cursor::new(&bytes[offset..]), ts_obj)
                .map_err(|e| anyhow!("Failed to decode Part-10 dataset ({ts_uid}): {e}"))?;
            Ok((obj, ts_uid))
        }
        None => {
            let (obj, ts) = decode_bare_dataset(bytes)?;
            Ok((obj, ts.to_string()))
        }
    }
}

/// Decode a *legacy* bare DICOM dataset (no Part-10 file-meta header) whose
/// transfer syntax is unknown — as written by this broker before the Part-10
/// storage switch. New files carry their transfer syntax in the File Meta
/// group and never reach this path.
///
/// The broker only stored uncompressed datasets (DIMSE negotiates Explicit /
/// Implicit VR LE; DICOMWeb STOW datasets whose non-pixel elements are always
/// Explicit VR LE), so we try Explicit VR LE first, then Implicit VR LE, and
/// accept the first that both decodes and carries the four required UIDs.
/// Explicit-first plus that validation makes a wrong guess very unlikely.
/// Returns the parsed object and the inferred transfer-syntax UID.
fn decode_bare_dataset(bytes: &[u8]) -> Result<(InMemDicomObject, &'static str)> {
    let candidates = [
        (EXPLICIT_VR_LITTLE_ENDIAN.erased(), EXPLICIT_VR_LITTLE_ENDIAN.uid()),
        (IMPLICIT_VR_LITTLE_ENDIAN.erased(), IMPLICIT_VR_LITTLE_ENDIAN.uid()),
    ];
    let mut last_err: Option<anyhow::Error> = None;
    for (ts_obj, ts_uid) in &candidates {
        match InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(bytes), ts_obj) {
            // Require the mandatory UIDs to be present so a mis-decode under the
            // wrong syntax (which yields garbage) is rejected in favour of the next.
            Ok(obj) if extract_instance_metadata(&obj).is_ok() => return Ok((obj, ts_uid)),
            Ok(_) => last_err = Some(anyhow!("decoded as {ts_uid} but required UIDs missing")),
            Err(e) => last_err = Some(anyhow!("decode as {ts_uid} failed: {e}")),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not decode dataset")))
}

/// Recursively collect every `*.dcm` file under `root` (skipping the SQLite
/// database files). Errors reading a directory are logged and skipped rather
/// than aborting the whole walk.
fn walk_dcm_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                warn!(path = %dir.display(), error = %e, "Cannot read archive directory");
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("dcm") {
                out.push(path);
            }
        }
    }
    out
}

// ── FHIR Subscription persistence ────────────────────────────────────────────

#[derive(Clone)]
pub struct SubscriptionRow {
    pub id:            String,
    pub status:        String,
    pub criteria:      String,
    pub reason:        String,
    pub endpoint:      String,
    pub payload_type:  String,
    pub headers:       String,  // JSON array of "Name: Value" strings
    pub created_at:    i64,
    pub error_message: Option<String>,
}

impl ArchiveStore {
    pub fn insert_subscription(&self, row: &SubscriptionRow) -> Result<()> {
        let conn = self.db.get()?;
        conn.execute(
            "INSERT INTO fhir_subscriptions \
             (id, status, criteria, reason, endpoint, payload_type, headers, created_at, error_message) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                row.id, row.status, row.criteria, row.reason,
                row.endpoint, row.payload_type, row.headers,
                row.created_at, row.error_message,
            ],
        )?;
        Ok(())
    }

    pub fn get_subscription(&self, id: &str) -> Result<Option<SubscriptionRow>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, status, criteria, reason, endpoint, payload_type, headers, created_at, error_message \
             FROM fhir_subscriptions WHERE id = ?1"
        )?;
        let mut rows = stmt.query(rusqlite::params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(subscription_row_from_row(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn list_subscriptions(&self) -> Result<Vec<SubscriptionRow>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT id, status, criteria, reason, endpoint, payload_type, headers, created_at, error_message \
             FROM fhir_subscriptions ORDER BY created_at"
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(subscription_row_from_row(row))
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r??);
        }
        Ok(result)
    }

    pub fn delete_subscription(&self, id: &str) -> Result<bool> {
        let conn = self.db.get()?;
        let n = conn.execute("DELETE FROM fhir_subscriptions WHERE id = ?1", rusqlite::params![id])?;
        Ok(n > 0)
    }

    pub fn update_subscription_status(&self, id: &str, status: &str, error: Option<&str>) -> Result<()> {
        let conn = self.db.get()?;
        conn.execute(
            "UPDATE fhir_subscriptions SET status = ?1, error_message = ?2 WHERE id = ?3",
            rusqlite::params![status, error, id],
        )?;
        Ok(())
    }
}

fn subscription_row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SubscriptionRow> {
    Ok(SubscriptionRow {
        id:            row.get(0)?,
        status:        row.get(1)?,
        criteria:      row.get(2)?,
        reason:        row.get(3)?,
        endpoint:      row.get(4)?,
        payload_type:  row.get(5)?,
        headers:       row.get(6)?,
        created_at:    row.get(7)?,
        error_message: row.get(8)?,
    })
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
