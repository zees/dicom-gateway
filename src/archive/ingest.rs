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
//! The write path: persisting an incoming instance to disk as a Part-10 file
//! and (over)writing its row in the `instances` index, plus the low-level
//! row insert/delete primitives shared with the startup reconcile.

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use super::part10::sanitize_uid;
use super::rows::InstanceMetadata;
use crate::backend::Stored;
use crate::dicomweb::part10::part10_header;
use super::ArchiveStore;

/// Suffix of a file being written; the startup reconcile deletes leftovers.
pub(super) const TMP_SUFFIX: &str = ".tmp";

/// `<sop>.dcm` → `<sop>.dcm.tmp`, beside it, so the final rename stays on one
/// filesystem.
pub(super) fn tmp_path_for(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(TMP_SUFFIX);
    PathBuf::from(name)
}

/// Move `tmp` to `dst` unless `dst` exists. Returns `false` when `dst` was
/// already there; `tmp` is then left for the caller to drop or use.
///
/// A hard link fails atomically when the target exists, on Unix and on NTFS.
/// A filesystem without hard links falls back to an existence check and a
/// rename, which is not atomic but no worse than before.
fn publish_noreplace(tmp: &Path, dst: &Path) -> Result<bool> {
    match std::fs::hard_link(tmp, dst) {
        Ok(()) => {
            let _ = std::fs::remove_file(tmp);
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(_) if dst.exists() => Ok(false),
        Err(_) => {
            std::fs::rename(tmp, dst)
                .with_context(|| format!("Cannot move DICOM file into place: {}", dst.display()))?;
            Ok(true)
        }
    }
}

/// A batch entry whose file is already on disk, awaiting its index row.
pub struct PendingRow {
    pub file_path: String,
    pub transfer_syntax: String,
    pub meta: InstanceMetadata,
}

impl ArchiveStore {
    pub fn store_instance(
        &self,
        raw_bytes: &[u8],
        transfer_syntax: &str,
        meta: &InstanceMetadata,
    ) -> Result<Stored> {
        let Some(file_path_str) = self.write_instance_file(raw_bytes, transfer_syntax, meta)? else {
            return Ok(Stored::AlreadyStored);
        };
        self.insert_row(&file_path_str, transfer_syntax, meta)?;

        info!(sop_instance = %meta.sop_instance_uid, study = %meta.study_instance_uid,
              "Instance stored in archive");
        Ok(Stored::New)
    }

    /// Write the instance file and return its path (no DB row yet) — the
    /// filesystem half of [`store_instance`](Self::store_instance), used by
    /// the batch path so all rows can share one transaction.
    ///
    /// The archive keeps the **first** copy of an instance (plan 32): if the
    /// SOP Instance UID is already stored, nothing is written and `Ok(None)`
    /// is returned, so a re-send can never overwrite a file — in particular
    /// not one whose patient data was corrected on the Patients page.
    pub fn write_instance_file(
        &self,
        raw_bytes: &[u8],
        transfer_syntax: &str,
        meta: &InstanceMetadata,
    ) -> Result<Option<String>> {
        if self.is_stored(&meta.sop_instance_uid)? {
            debug!(sop_instance = %meta.sop_instance_uid, "Instance already stored; incoming copy dropped");
            return Ok(None);
        }
        let study_dir = sanitize_uid(&meta.study_instance_uid);
        let series_dir = sanitize_uid(&meta.series_instance_uid);
        let file_dir = self.dir.join(&study_dir).join(&series_dir);
        std::fs::create_dir_all(&file_dir)
            .with_context(|| format!("Cannot create directory: {}", file_dir.display()))?;

        let file_path = file_dir.join(format!("{}.dcm", sanitize_uid(&meta.sop_instance_uid)));
        let tmp_path = tmp_path_for(&file_path);
        // Persist as a self-describing Part-10 file (preamble + File Meta +
        // dataset) so the transfer syntax lives on disk and the file is readable
        // by any DICOM tool. Two writes — header, then the dataset bytes
        // verbatim — so the instance is never concatenated in memory and
        // never re-encoded. Written beside the target first, so a crash never
        // leaves a half-written `.dcm` that would block every later copy.
        let header = part10_header(&meta.sop_class_uid, &meta.sop_instance_uid, transfer_syntax)?;
        {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp_path)
                .with_context(|| format!("Cannot create DICOM file: {}", tmp_path.display()))?;
            file.write_all(&header)
                .and_then(|()| file.write_all(raw_bytes))
                .with_context(|| format!("Cannot write DICOM file: {}", tmp_path.display()))?;
        }
        if publish_noreplace(&tmp_path, &file_path)? {
            debug!(path = %file_path.display(), "DICOM file written");
            return Ok(Some(file_path.to_string_lossy().to_string()));
        }
        // A file is there without an index row: a copy arriving at the same
        // moment, or a file the startup reconcile has not indexed. It is the
        // first copy — index it and drop this one. Only a file that cannot be
        // read as an instance (a truncated leftover) is replaced.
        if self.index_existing_file(&file_path).is_ok() {
            debug!(path = %file_path.display(), "Unindexed copy already on disk; incoming copy dropped");
            let _ = std::fs::remove_file(&tmp_path);
            return Ok(None);
        }
        std::fs::rename(&tmp_path, &file_path)
            .with_context(|| format!("Cannot replace unreadable DICOM file: {}", file_path.display()))?;
        warn!(path = %file_path.display(), "Replaced an unreadable archive file with the incoming copy");
        Ok(Some(file_path.to_string_lossy().to_string()))
    }

    /// Whether `sop_instance_uid` has an index row whose file exists. A row
    /// without a file is stale (the startup reconcile would prune it), so it
    /// does not count.
    pub fn is_stored(&self, sop_instance_uid: &str) -> Result<bool> {
        let conn = self.db.get()?;
        let path: Option<String> = conn
            .query_row(
                "SELECT file_path FROM instances WHERE sop_instance_uid = ?1",
                rusqlite::params![sop_instance_uid],
                |row| row.get(0),
            )
            .optional()?;
        Ok(path.is_some_and(|p| std::path::Path::new(&p).exists()))
    }

    /// Insert every pending row inside **one** transaction — a batch pays a
    /// single WAL commit instead of one per instance.
    pub fn insert_rows_batch<'a>(
        &self,
        rows: impl IntoIterator<Item = &'a PendingRow>,
    ) -> Result<()> {
        let conn = self.db.get()?;
        let tx = conn
            .unchecked_transaction()
            .context("Failed to open archive DB transaction")?;
        for row in rows {
            Self::insert_row_on(&tx, &row.file_path, &row.transfer_syntax, &row.meta)?;
        }
        tx.commit().context("Failed to commit archive DB transaction")?;
        Ok(())
    }

    /// Insert (or replace) a single instance row pointing at `file_path`. Unlike
    /// [`store_instance`](Self::store_instance) this performs no filesystem write —
    /// it is used both by `store_instance` (after it writes the file) and by the
    /// startup reconcile, which indexes files already on disk.
    pub(crate) fn insert_row(&self, file_path: &str, transfer_syntax: &str, meta: &InstanceMetadata) -> Result<()> {
        let conn = self.db.get()?;
        Self::insert_row_on(&conn, file_path, transfer_syntax, meta)
    }

    /// [`insert_row`](Self::insert_row) on a caller-provided connection (or
    /// transaction), so batches can share one.
    fn insert_row_on(
        conn: &rusqlite::Connection,
        file_path: &str,
        transfer_syntax: &str,
        meta: &InstanceMetadata,
    ) -> Result<()> {
        // The file is in place (just written, or found by the reconcile), so
        // its size is one stat of a cached inode. A failed stat leaves it NULL
        // for a size query to fill in later.
        let file_size = std::fs::metadata(file_path).ok().map(|m| m.len() as i64);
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
                series_date, series_time, patient_age, issuer_of_patient_id, file_size,
                referring_physician_name, pps_start_date, pps_start_time,
                number_of_frames, bits_allocated
            ) VALUES (
                ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,
                ?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32,?33,?34,?35,?36,?37,?38,
                ?39,?40,?41,?42,?43,?44,?45,?46,?47,?48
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
                meta.issuer_of_patient_id, file_size,
                // '' rather than NULL: NULL is what the startup backfill fills in.
                meta.referring_physician_name.as_deref().unwrap_or(""),
                meta.pps_start_date.as_deref().unwrap_or(""),
                meta.pps_start_time.as_deref().unwrap_or(""),
                meta.number_of_frames.as_deref().unwrap_or(""),
                meta.bits_allocated.as_deref().unwrap_or(""),
            ],
        ).context("Failed to insert instance into archive DB")?;
        // The file may not be the one the cached attributes were read from.
        Self::forget_attrs(conn, &meta.sop_instance_uid)?;
        Ok(())
    }

    /// Delete the row for a single SOP Instance UID. Used by the reconcile prune
    /// pass when a file has disappeared from disk.
    pub(super) fn delete_instance(&self, sop_instance_uid: &str) -> Result<()> {
        let conn = self.db.get()?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM instances WHERE sop_instance_uid = ?1",
            rusqlite::params![sop_instance_uid],
        )?;
        Self::forget_attrs(&tx, sop_instance_uid)?;
        tx.commit()?;
        Ok(())
    }
}
