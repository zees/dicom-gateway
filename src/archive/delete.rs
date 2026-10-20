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
//! Deleting instances from the archive (non-standard DICOMWeb extension).
//!
//! Ordering invariant: files are unlinked **before** their index rows are
//! deleted, and a row is only deleted once its file is gone. The startup
//! reconcile ([`super::reconcile`]) re-indexes any on-disk file without a row
//! and prunes any row without a file, so violating this order would resurrect
//! deleted instances.

use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::path::PathBuf;
use tracing::warn;

use super::changes::NewChange;
use super::ArchiveStore;

/// Scope of a delete request. Unlike retrieve (which matches the leaf UID
/// only), every UID from the request path must match — deleting is
/// destructive, so a wrong parent UID matches nothing instead of removing
/// data under a different study or series.
pub enum DeleteScope<'a> {
    Study { study_uid: &'a str },
    Series { study_uid: &'a str, series_uid: &'a str },
    Instance { study_uid: &'a str, series_uid: &'a str, sop_uid: &'a str },
}

impl DeleteScope<'_> {
    /// The change-log entry for this scope: the UIDs the scope names, and NULL
    /// below them. A client reading the feed re-queries the named scope and
    /// finds what is actually left, so naming the removed instances one by one
    /// would cost rows without telling it anything more.
    fn to_change(&self, patient_id: Option<String>) -> NewChange {
        let (study, series, sop) = match self {
            DeleteScope::Study { study_uid } => (Some(*study_uid), None, None),
            DeleteScope::Series { study_uid, series_uid } => {
                (Some(*study_uid), Some(*series_uid), None)
            }
            DeleteScope::Instance { study_uid, series_uid, sop_uid } => {
                (Some(*study_uid), Some(*series_uid), Some(*sop_uid))
            }
        };
        NewChange::deleted(
            patient_id,
            study.map(str::to_string),
            series.map(str::to_string),
            sop.map(str::to_string),
        )
    }
}

impl ArchiveStore {
    /// Delete every instance in scope (files first, then index rows, then
    /// now-empty series/study directories). Returns the number of instances
    /// removed; `Ok(0)` means nothing matched.
    ///
    /// On partial failure the rows for successfully unlinked files are still
    /// committed (keeping index and disk consistent) and an error is returned;
    /// a retry deletes the remainder. An instance stored concurrently into the
    /// same scope may be missed or removed depending on timing — there is no
    /// archive-level locking.
    pub fn delete_scope(&self, scope: &DeleteScope) -> Result<usize> {
        let targets = self.query_delete_targets(scope)?;
        if targets.is_empty() {
            return Ok(0);
        }

        // Unlink files. A file already gone is a stale row (reconcile would
        // prune it anyway), so treat NotFound as success.
        let mut removed: Vec<(String, PathBuf)> = Vec::with_capacity(targets.len());
        let mut patient_id: Option<String> = None;
        let mut failed = 0usize;
        for (sop_uid, path, patient) in targets {
            let unlinked = match std::fs::remove_file(&path) {
                Ok(()) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "Could not remove instance file");
                    failed += 1;
                    false
                }
            };
            if unlinked {
                // First non-NULL wins: one `Deleted` entry covers the scope, and
                // every instance under one study carries the same PatientID.
                patient_id = patient_id.or(patient);
                removed.push((sop_uid, path));
            }
        }

        // Remove the index rows for the unlinked files in one transaction, and
        // record the deletion inside it: a change the log claims must be a
        // change that actually committed.
        let conn = self.db.get()?;
        let tx = conn
            .unchecked_transaction()
            .context("Failed to open archive DB transaction")?;
        for (sop_uid, _) in &removed {
            tx.execute(
                "DELETE FROM instances WHERE sop_instance_uid = ?1",
                rusqlite::params![sop_uid],
            )?;
            Self::forget_attrs(&tx, sop_uid)?;
        }
        if self.changes_enabled() {
            Self::record_change_on(&tx, &scope.to_change(patient_id))?;
        }
        tx.commit().context("Failed to commit archive DB transaction")?;

        // Prune now-empty series directories, then study directories.
        // `remove_dir` refuses non-empty directories, so this never touches
        // instances outside the scope.
        let series_dirs: BTreeSet<PathBuf> =
            removed.iter().filter_map(|(_, p)| p.parent().map(PathBuf::from)).collect();
        let study_dirs: BTreeSet<PathBuf> =
            series_dirs.iter().filter_map(|p| p.parent().map(PathBuf::from)).collect();
        for dir in series_dirs.iter().chain(study_dirs.iter()) {
            if *dir != self.dir && dir.starts_with(&self.dir) {
                let _ = std::fs::remove_dir(dir);
            }
        }

        if failed > 0 {
            bail!(
                "deleted {} of {} instances; {failed} file(s) could not be removed",
                removed.len(),
                removed.len() + failed
            );
        }
        Ok(removed.len())
    }

    /// SOP Instance UID, file path and `PatientID` of every row matching the
    /// scope, with all path UIDs enforced (see [`DeleteScope`]).
    fn query_delete_targets(
        &self,
        scope: &DeleteScope,
    ) -> Result<Vec<(String, PathBuf, Option<String>)>> {
        const SELECT: &str = "SELECT sop_instance_uid, file_path, patient_id FROM instances WHERE ";
        let (sql, params) = match scope {
            DeleteScope::Study { study_uid } => (
                format!("{SELECT}study_instance_uid = ?1"),
                vec![study_uid.to_string()],
            ),
            DeleteScope::Series { study_uid, series_uid } => (
                format!("{SELECT}study_instance_uid = ?1 AND series_instance_uid = ?2"),
                vec![study_uid.to_string(), series_uid.to_string()],
            ),
            DeleteScope::Instance { study_uid, series_uid, sop_uid } => (
                format!(
                    "{SELECT}study_instance_uid = ?1 AND series_instance_uid = ?2 \
                     AND sop_instance_uid = ?3"
                ),
                vec![study_uid.to_string(), series_uid.to_string(), sop_uid.to_string()],
            ),
        };
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(row.get::<_, String>(1)?),
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}
