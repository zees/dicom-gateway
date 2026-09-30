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
//! Bytes on disk per study, series or instance, from the `file_size` column.
//!
//! Rows indexed before the column existed hold NULL until the startup
//! reconcile records their size; a query that meets one stats its file there
//! and then, so an answer never undercounts while the reconcile is running.

use anyhow::{Context, Result};
use std::collections::HashMap;

use super::retrieve::ScopeColumn;
use super::ArchiveStore;

/// UIDs bound in one statement, well under SQLite's variable limit.
const CHUNK: usize = 500;

impl ScopeColumn {
    fn column(self) -> &'static str {
        match self {
            ScopeColumn::Study => "study_instance_uid",
            ScopeColumn::Series => "series_instance_uid",
            ScopeColumn::Instance => "sop_instance_uid",
        }
    }
}

impl ArchiveStore {
    /// Total bytes on disk of every instance under each UID. A UID with no
    /// instances is absent from the answer.
    pub fn file_sizes(&self, scope: ScopeColumn, uids: &[String]) -> Result<HashMap<String, u64>> {
        let column = scope.column();
        let mut out = HashMap::with_capacity(uids.len());
        for chunk in uids.chunks(CHUNK) {
            let marks = vec!["?"; chunk.len()].join(",");
            self.fill_missing_sizes(&format!(
                "SELECT sop_instance_uid, file_path FROM instances
                 WHERE file_size IS NULL AND {column} IN ({marks})"
            ), chunk)?;

            let conn = self.db.get()?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {column}, COALESCE(SUM(file_size), 0) FROM instances
                 WHERE {column} IN ({marks}) GROUP BY {column}"
            ))?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64))
            })?;
            for row in rows {
                let (uid, bytes) = row?;
                out.insert(uid, bytes);
            }
        }
        Ok(out)
    }

    /// Stat the file of every row `sql` selects (`sop_instance_uid, file_path`)
    /// and record its size. A file that cannot be read is left NULL — the
    /// reconcile prunes it if it is gone.
    fn fill_missing_sizes(&self, sql: &str, params: &[String]) -> Result<()> {
        let missing: Vec<(String, String)> = {
            let conn = self.db.get()?;
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<Result<_, _>>()?
        };
        let sizes: Vec<(String, u64)> = missing
            .into_iter()
            .filter_map(|(sop, path)| std::fs::metadata(path).ok().map(|m| (sop, m.len())))
            .collect();
        if sizes.is_empty() {
            return Ok(());
        }
        self.set_file_sizes(&sizes)
    }

    /// Record the size of each instance, in one transaction.
    pub(super) fn set_file_sizes(&self, sizes: &[(String, u64)]) -> Result<()> {
        let conn = self.db.get()?;
        let tx = conn
            .unchecked_transaction()
            .context("Failed to open archive DB transaction")?;
        {
            let mut stmt = tx.prepare("UPDATE instances SET file_size = ?2 WHERE sop_instance_uid = ?1")?;
            for (sop, bytes) in sizes {
                stmt.execute(rusqlite::params![sop, *bytes as i64])?;
            }
        }
        tx.commit().context("Failed to commit archive DB transaction")?;
        Ok(())
    }
}
