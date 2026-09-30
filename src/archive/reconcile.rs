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
