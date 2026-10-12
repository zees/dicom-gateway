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
//! Local DICOM archive backed by SQLite + filesystem.
//!
//! All public methods are synchronous and must be called from within
//! `tokio::task::block_in_place` (or a dedicated blocking thread).
//!
//! The implementation is split across focused submodules, all hanging off the
//! [`ArchiveStore`] handle defined here:
//!
//! * [`pool`] — the blocking SQLite connection pool;
//! * [`schema`] — table DDL and additive migrations;
//! * [`rows`] — the plain data types crossing the public API;
//! * [`ingest`] — the write path (store instance, index a row);
//! * [`delete`] — the non-standard DICOMWeb delete (files + rows);
//! * [`reconcile`] — startup DB ↔ filesystem sync;
//! * [`cfind`] — C-FIND querying and filter translation;
//! * [`extended`] — IMAGE-level keys without a column, read from the files
//!   and cached in `instance_attrs` (plan 37);
//! * [`response`] — building C-FIND response datasets;
//! * [`retrieve`] — C-GET/C-MOVE file lookup;
//! * [`sizes`] — bytes on disk per study, series or instance;
//! * [`metadata`] — extracting indexed attributes from a dataset;
//! * [`part10`] — Part-10 (de)serialization of on-disk files;
//! * [`subscriptions`] — FHIR subscription persistence;
//! * [`changes`] — the monotonic change log behind the `/changes` feed;
//! * [`modify`] — rewriting top-level attributes of a stored file in place;
//! * [`patients`] — patient listing and correct/merge/move/undo (plan 32).

use anyhow::{Context, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::sync::Mutex;
use tracing::{debug, info, warn};

mod cfind;
mod changes;
mod delete;
mod extended;
mod ingest;
mod metadata;
mod modify;
mod part10;
mod patients;
mod pool;
mod reconcile;
mod response;
mod retrieve;
mod rows;
mod schema;
mod sizes;
mod subscriptions;

use pool::{open_db_connection, ConnectionPool};
use schema::{
    CREATE_CHANGES_SQL, CREATE_INSTANCE_ATTRS_SQL, CREATE_PATIENT_OPS_SQL, CREATE_SCHEMA_SQL,
    CREATE_SUBSCRIPTIONS_SQL, MIGRATE_ADD_COLUMNS,
};

// Public API surface, re-exported so callers use `crate::archive::*`.
pub use changes::{start_change_recorder_task, ChangeRow};
pub use extended::{Phases, QueryLevel};
pub use metadata::extract_instance_metadata;
pub(crate) use metadata::ARCHIVE_INDEXED_TAGS;
pub use part10::open_instance_payload;
#[cfg(test)]
pub use part10::{read_instance_bytes, STREAM_FROM_FILE_MIN};
pub use delete::DeleteScope;
pub use patients::{PatientOpBusy, PatientOpJob, PatientOpKind, PatientOpRequest, PatientValues};
pub use retrieve::ScopeColumn;
pub use ingest::PendingRow;
pub use rows::*;

// Re-exports used only by the test module's `use super::*`.
#[cfg(test)]
use cfind::{cfind_to_archive_filters, dicom_to_sql_like};
#[cfg(test)]
use response::{instance_row_to_cfind_dataset, series_row_to_cfind_dataset, study_row_to_cfind_dataset};
#[cfg(test)]
use metadata::compute_patient_age;
#[cfg(test)]
use part10::sanitize_uid;
#[cfg(test)]
use response::elem_str;
// `pub` so the DICOMWeb server's tests can seed a change log directly; the
// production callers of these all live inside this module.
#[cfg(test)]
pub use changes::{NewChange, CHANGE_DELETED, CHANGE_LAGGED, CHANGE_NEW_INSTANCE};

// ── ArchiveStore ──────────────────────────────────────────────────────────────

pub struct ArchiveStore {
    db: ConnectionPool,
    pub dir: PathBuf,
    /// `[archive] changes` — whether ingest and delete append to the change log.
    changes_enabled: AtomicBool,
    /// Cached lowest retained `seq`, so a `/changes` poll can answer
    /// `truncated` without querying `MIN(seq)` every time.
    changes_oldest: AtomicI64,
    /// A patient operation is running (one at a time).
    patient_op_busy: AtomicBool,
    /// Live progress of the running patient operation.
    patient_progress: Mutex<Option<patients::Progress>>,
    /// Files read for instance-level queries (plan 37), so tests can tell a
    /// cached answer from one read from the files.
    #[cfg(test)]
    attr_file_reads: std::sync::atomic::AtomicUsize,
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
        conn.execute_batch(CREATE_CHANGES_SQL)
            .context("Failed to create changes schema")?;
        conn.execute_batch(CREATE_PATIENT_OPS_SQL)
            .context("Failed to create patient operations schema")?;
        conn.execute_batch(CREATE_INSTANCE_ATTRS_SQL)
            .context("Failed to create instance attribute cache")?;

        // A new database has no older rows to fill columns in for.
        let empty: bool = conn.query_row("SELECT NOT EXISTS (SELECT 1 FROM instances)", [], |r| r.get(0))?;
        if empty {
            conn.execute_batch(&format!("PRAGMA user_version = {}", reconcile::SCHEMA_VERSION_LATEST))?;
        }

        info!(db = %db_path.display(), "Archive database opened");
        let store = Self {
            db: ConnectionPool::new(conn, db_path),
            dir,
            changes_enabled: AtomicBool::new(false),
            changes_oldest: AtomicI64::new(0),
            patient_op_busy: AtomicBool::new(false),
            patient_progress: Mutex::new(None),
            #[cfg(test)]
            attr_file_reads: Default::default(),
        };
        store.refresh_changes_oldest();
        if let Err(e) = store.recover_patient_ops() {
            warn!(error = %format!("{e:#}"), "Could not recover an interrupted patient operation");
        }
        Ok(store)
    }

    pub fn ping(&self) -> Result<()> {
        let conn = self.db.get()?;
        conn.query_row("SELECT 1", [], |_| Ok(()))?;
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
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
