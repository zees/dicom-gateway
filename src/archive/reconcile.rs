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
//! Startup reconciliation: a two-way sync between the `instances` index and the
//! `.dcm` files on disk, so a lost, empty, or stale database is rebuilt from
//! whatever the gateway previously wrote to its archive directory.

use anyhow::{Context, Result};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use tracing::{debug, info, warn};

use super::metadata::extract_instance_metadata;
use super::part10::decode_stored_dataset;
use super::rows::ReconcileStats;
use super::ArchiveStore;

impl ArchiveStore {
    /// Reconcile the `instances` table against the `.dcm` files on disk.
    ///
    /// Two-way sync used at startup so a lost, empty, or stale database is
    /// rebuilt from whatever this gateway previously wrote to `self.dir`:
    /// * files present on disk but missing from the DB are indexed (added);
    /// * DB rows whose file has disappeared are pruned.
    ///
    /// Files are stored as bare datasets (no Part-10 meta), so the transfer
    /// syntax is not recorded in the file; it is inferred (Explicit vs Implicit
    /// VR LE) — see [`decode_bare_dataset`](super::part10). Per-file failures are
    /// logged and counted in [`ReconcileStats::errors`] without aborting the scan.
    pub fn reconcile_with_filesystem(&self) -> Result<ReconcileStats> {
        let mut stats = ReconcileStats::default();

        // 1. Snapshot the current index: sop_uid -> file_path, plus the set of
        //    already-indexed paths (so unchanged files are skipped without decoding).
        //    Rows still without a file size (indexed before it was recorded)
        //    are noted, so the stat the prune pass makes anyway fills it in.
        let mut without_size: HashSet<String> = HashSet::new();
        let indexed: HashMap<String, String> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare(
                "SELECT sop_instance_uid, file_path, file_size IS NULL FROM instances",
            )?;
            let mut rows = stmt.query([])?;
            let mut indexed = HashMap::new();
            while let Some(row) = rows.next()? {
                let sop_uid: String = row.get(0)?;
                if row.get::<_, bool>(2)? {
                    without_size.insert(sop_uid.clone());
                }
                indexed.insert(sop_uid, row.get::<_, String>(1)?);
            }
            indexed
        };
        let indexed_paths: HashSet<&str> = indexed.values().map(String::as_str).collect();

        // 2. Prune: any indexed row whose file no longer exists on disk.
        let mut sizes = Vec::new();
        for (sop_uid, file_path) in &indexed {
            match std::fs::metadata(file_path) {
                Ok(m) => {
                    if without_size.contains(sop_uid) {
                        sizes.push((sop_uid.clone(), m.len()));
                    }
                }
                Err(_) => {
                    self.delete_instance(sop_uid)?;
                    debug!(sop_instance = %sop_uid, path = %file_path, "Pruned missing archive file");
                    stats.pruned += 1;
                }
            }
        }
        if !sizes.is_empty() {
            self.set_file_sizes(&sizes)?;
            info!(rows = sizes.len(), "Recorded file sizes for archive rows indexed without one");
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
        if let Err(e) = self.backfill_issuer() {
            warn!(error = %format!("{e:#}"), "Could not fill in Issuer of Patient ID for older rows");
        } else if let Err(e) = self.backfill_columns() {
            warn!(error = %format!("{e:#}"), "Could not fill in the plan 37 columns for older rows");
        }
        Ok(stats)
    }

    /// Once per database: read Issuer of Patient ID for rows indexed before
    /// the column existed (plan 32). Rows added since carry it already.
    fn backfill_issuer(&self) -> Result<()> {
        let version: i64 = self.db.get()?.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version >= SCHEMA_VERSION_ISSUER {
            return Ok(());
        }
        let rows: Vec<(String, String, String)> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare(
                "SELECT sop_instance_uid, file_path, transfer_syntax FROM instances WHERE issuer_of_patient_id IS NULL",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut filled = 0usize;
        for (sop, path, ts) in rows {
            let Some(issuer) = read_issuer(Path::new(&path), &ts) else { continue };
            let conn = self.db.get()?;
            conn.execute(
                "UPDATE instances SET issuer_of_patient_id = ?2 WHERE sop_instance_uid = ?1",
                rusqlite::params![sop, issuer],
            )?;
            filled += 1;
        }
        self.db.get()?.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION_ISSUER}"))?;
        info!(filled, "Issuer of Patient ID filled in for older rows");
        Ok(())
    }

    /// Once per database: read Referring Physician's Name, Performed
    /// Procedure Step Start Date/Time, Number of Frames and Bits Allocated
    /// for rows indexed before those columns existed (plan 37). Rows added
    /// since carry them, `''` when absent, so NULL marks exactly the rows not
    /// read yet. One pass for all five, so a database older than both sets
    /// of columns reads each file once.
    pub(super) fn backfill_columns(&self) -> Result<()> {
        use crate::dimse::scp::mapping::{
            TAG_BITS_ALLOCATED, TAG_NUMBER_OF_FRAMES, TAG_PPS_START_DATE, TAG_PPS_START_TIME,
            TAG_REFERRING_PHYSICIAN_NAME,
        };
        let version: i64 = self.db.get()?.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version >= SCHEMA_VERSION_IMAGE_KEYS {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let rows: Vec<(String, String, String)> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare(
                "SELECT sop_instance_uid, file_path, transfer_syntax FROM instances \
                 WHERE referring_physician_name IS NULL OR bits_allocated IS NULL",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let (mut filled, mut failed) = (0usize, 0usize);
        for (sop, path, ts) in rows {
            // The token-level read stops at the pixel data; private groups
            // before these attributes can be larger than a fixed probe.
            let meta = match crate::dicomweb::part10_read::read_metadata(Path::new(&path), &ts) {
                Ok(meta) => meta,
                Err(e) => {
                    debug!(path = %path, error = %format!("{e:#}"), "Backfill could not read archive file");
                    failed += 1;
                    continue;
                }
            };
            let get = |tag| {
                meta.dataset
                    .element(tag)
                    .ok()
                    .and_then(|e| e.to_str().ok())
                    .map(|s| s.trim().trim_end_matches('\0').to_string())
                    .unwrap_or_default()
            };
            self.db.get()?.execute(
                "UPDATE instances SET referring_physician_name = ?2, pps_start_date = ?3, pps_start_time = ?4, \
                 number_of_frames = ?5, bits_allocated = ?6 WHERE sop_instance_uid = ?1",
                rusqlite::params![
                    sop, get(TAG_REFERRING_PHYSICIAN_NAME), get(TAG_PPS_START_DATE), get(TAG_PPS_START_TIME),
                    get(TAG_NUMBER_OF_FRAMES), get(TAG_BITS_ALLOCATED),
                ],
            )?;
            filled += 1;
        }
        self.db.get()?.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION_IMAGE_KEYS}"))?;
        info!(filled, failed, elapsed_ms = started.elapsed().as_millis() as u64,
              "Referring Physician, PPS start, Number of Frames and Bits Allocated filled in for older rows");
        Ok(())
    }

    /// Read a stored `.dcm` file, determine its transfer syntax, extract its
    /// metadata, and insert a DB row pointing at the existing path (no rewrite).
    /// Handles both current Part-10 files (TS read from the File Meta group) and
    /// legacy bare-dataset files (TS inferred).
    pub(super) fn index_existing_file(&self, path: &Path) -> Result<()> {
        let bytes = std::fs::read(path)
            .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
        let (obj, ts) = decode_stored_dataset(&bytes)?;
        let meta = extract_instance_metadata(&obj)?;
        self.insert_row(&path.to_string_lossy(), &ts, &meta)?;
        debug!(path = %path.display(), ts = %ts, "Indexed existing archive file");
        Ok(())
    }
}

/// `PRAGMA user_version` from which every row carries its issuer.
pub(super) const SCHEMA_VERSION_ISSUER: i64 = 1;

/// `PRAGMA user_version` from which every row carries Referring Physician's
/// Name, the PPS start date and time, Number of Frames and Bits Allocated.
/// Version 2 marked the first three alone; a database there is backfilled
/// again for the other two.
pub(super) const SCHEMA_VERSION_IMAGE_KEYS: i64 = 3;

/// What a new database starts at: it has no older rows to fill in.
pub(super) const SCHEMA_VERSION_LATEST: i64 = SCHEMA_VERSION_IMAGE_KEYS;

/// Issuer of Patient ID of a stored file, from its first bytes.
fn read_issuer(path: &Path, fallback_ts: &str) -> Option<String> {
    use std::io::Read;
    use super::modify::TAG_ISSUER_OF_PATIENT_ID;
    let mut head = Vec::new();
    std::fs::File::open(path).ok()?.take(64 << 10).read_to_end(&mut head).ok()?;
    let (ts, offset) = super::part10::parse_part10_header(&head).unwrap_or((fallback_ts.to_string(), 0));
    let obj = crate::dimse::scp::pdu::read_sparse_dataset(
        &head[offset..],
        ts.trim_end_matches('\0'),
        &[TAG_ISSUER_OF_PATIENT_ID],
        TAG_ISSUER_OF_PATIENT_ID,
    )
    .ok()?;
    let value = obj.element(TAG_ISSUER_OF_PATIENT_ID).ok()?.value().to_str().ok()?.trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// A temp file is left over when an ingest or a patient change crashed
/// between writing it and moving it into place. The reconcile runs while the
/// frontends already accept data, so only files untouched for this long are
/// treated as leftovers — never one being written right now.
const TMP_LEFTOVER_AGE: std::time::Duration = std::time::Duration::from_secs(3600);

fn is_stale_tmp(path: &Path) -> bool {
    let is_tmp = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(&format!(".dcm{}", super::ingest::TMP_SUFFIX)));
    is_tmp
        && std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > TMP_LEFTOVER_AGE)
}

/// Recursively collect every `*.dcm` file under `root` (skipping the SQLite
/// database files), removing leftover temp files on the way. Errors reading a
/// directory are logged and skipped rather than aborting the whole walk.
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
            } else if is_stale_tmp(&path) {
                match std::fs::remove_file(&path) {
                    Ok(()) => debug!(path = %path.display(), "Removed leftover temp file"),
                    Err(e) => warn!(path = %path.display(), error = %e, "Cannot remove leftover temp file"),
                }
            }
        }
    }
    out
}
