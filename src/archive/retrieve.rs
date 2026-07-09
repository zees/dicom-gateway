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
//! C-GET / C-MOVE retrieval: resolving a study / series / instance UID to the
//! set of [`StoredInstance`] rows (file path + transfer syntax) the caller then
//! streams back from disk.

use anyhow::Result;
use std::path::PathBuf;

use super::rows::StoredInstance;
use super::ArchiveStore;

impl ArchiveStore {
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
