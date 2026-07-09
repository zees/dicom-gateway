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
//! CRUD persistence for FHIR subscriptions in the `fhir_subscriptions` table.

use anyhow::Result;

use super::rows::SubscriptionRow;
use super::ArchiveStore;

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
