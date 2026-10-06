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
//! The monotonic change log behind the **non-standard** `{mount}/changes` feed.
//!
//! Every stored or deleted instance appends a row to the `changes` table; a
//! client holds the highest `seq` it has seen and asks "what came after this?".
//! That turns "did anything arrive?" into one index seek instead of a content
//! query per poll.
//!
//! Two invariants the rest of the module exists to protect:
//!
//! * **`seq` never goes backwards.** The column is `AUTOINCREMENT`, so SQLite
//!   will not reuse a rowid freed by [`prune_changes`](ArchiveStore::prune_changes) —
//!   without it a pruned archive would hand out a `seq` a client already holds
//!   and silently skip every change in between.
//! * **A lost change is always visible as a loss.** Retention pruning and a
//!   lagged broadcast both drop changes; both are reported to the client as
//!   `truncated`, which tells it to refresh rather than trust its cursor.

use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use super::ArchiveStore;
use crate::tui::state::SubscriptionEvent;

/// A new instance was stored (C-STORE or STOW-RS).
pub const CHANGE_NEW_INSTANCE: &str = "NewInstance";
/// A study, series, or instance was removed via the DICOMWeb DELETE extension.
pub const CHANGE_DELETED: &str = "Deleted";
/// The recorder missed events because the broadcast channel overflowed. Carries
/// no coordinates — its only job is to make the gap visible as `truncated`.
pub const CHANGE_LAGGED: &str = "Lagged";

/// Flush the recorder's buffer once it holds this many events, so a burst pays
/// a bounded number of rows per transaction.
const FLUSH_MAX_EVENTS: usize = 500;
/// …or once this long has passed since the first buffered event, so a trickle
/// still reaches the log promptly.
const FLUSH_INTERVAL: Duration = Duration::from_millis(200);

/// One row of the change log, as returned at `level=instance`.
pub struct ChangeRow {
    pub seq: i64,
    pub change_type: String,
    pub patient_id: Option<String>,
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub sop_instance_uid: Option<String>,
    pub recorded_at: i64,
}

/// One distinct `(patient, study, series)` the log touched, for
/// `level=series`. Empty strings stand for a coordinate the entry did not name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedSeries {
    pub patient_id: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
}

/// A change about to be appended. All coordinates are optional: a `Deleted`
/// entry names only the UIDs its scope names, and `Lagged` names none.
#[derive(Default)]
pub struct NewChange {
    pub change_type: &'static str,
    pub patient_id: Option<String>,
    pub study_instance_uid: Option<String>,
    pub series_instance_uid: Option<String>,
    pub sop_instance_uid: Option<String>,
}

impl NewChange {
    pub fn deleted(
        patient_id: Option<String>,
        study_instance_uid: Option<String>,
        series_instance_uid: Option<String>,
        sop_instance_uid: Option<String>,
    ) -> Self {
        Self {
            change_type: CHANGE_DELETED,
            patient_id,
            study_instance_uid,
            series_instance_uid,
            sop_instance_uid,
        }
    }
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl ArchiveStore {
    /// Whether ingest and delete should append to the change log. Set once at
    /// startup from `[archive] changes`; `false` leaves the table untouched.
    pub fn changes_enabled(&self) -> bool {
        self.changes_enabled.load(Ordering::Relaxed)
    }

    pub fn set_changes_enabled(&self, enabled: bool) {
        self.changes_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Highest `seq` ever issued — the cursor a client with no history should
    /// start from.
    ///
    /// Falls back to `sqlite_sequence` when the table is empty, so a log that
    /// has been pruned (or manually cleared) still reports a head above every
    /// `seq` a client may already hold, instead of restarting at 0.
    pub fn changes_head(&self) -> Result<i64> {
        let conn = self.db.get()?;
        let max: Option<i64> =
            conn.query_row("SELECT MAX(seq) FROM changes", [], |r| r.get(0))?;
        if let Some(seq) = max {
            return Ok(seq);
        }
        let seeded: Option<i64> = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'changes'",
                [],
                |r| r.get(0),
            )
            .ok();
        Ok(seeded.unwrap_or(0))
    }

    /// Lowest `seq` still in the table, or `None` when it is empty.
    pub fn changes_oldest(&self) -> Result<Option<i64>> {
        let conn = self.db.get()?;
        let min: Option<i64> = conn.query_row("SELECT MIN(seq) FROM changes", [], |r| r.get(0))?;
        Ok(min)
    }

    /// Cached [`changes_oldest`](Self::changes_oldest), refreshed on open and
    /// after every prune, so a poll answers `truncated` without a second query.
    pub fn changes_oldest_cached(&self) -> i64 {
        self.changes_oldest.load(Ordering::Relaxed)
    }

    pub(super) fn refresh_changes_oldest(&self) {
        // An empty table retains nothing, so everything up to and including the
        // head is lost: report `head + 1` as the oldest retained seq.
        let oldest = match (self.changes_oldest(), self.changes_head()) {
            (Ok(Some(seq)), _) => seq,
            (Ok(None), Ok(head)) => head.saturating_add(1),
            _ => return,
        };
        self.changes_oldest.store(oldest, Ordering::Relaxed);
    }

    /// Append `entries` in one transaction. Returns the number of rows written.
    pub fn record_changes(&self, entries: &[NewChange]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let conn = self.db.get()?;
        let tx = conn
            .unchecked_transaction()
            .context("Failed to open archive DB transaction")?;
        for entry in entries {
            Self::record_change_on(&tx, entry)?;
        }
        tx.commit().context("Failed to commit archive DB transaction")?;
        Ok(entries.len())
    }

    /// [`record_changes`](Self::record_changes) for a single entry on a
    /// caller-provided connection, so a change can share the transaction of the
    /// write it describes (see [`super::delete`]).
    pub(super) fn record_change_on(
        conn: &rusqlite::Connection,
        entry: &NewChange,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO changes (
                 change_type, patient_id, study_instance_uid,
                 series_instance_uid, sop_instance_uid, recorded_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                entry.change_type,
                entry.patient_id,
                entry.study_instance_uid,
                entry.series_instance_uid,
                entry.sop_instance_uid,
                now_unix(),
            ],
        )?;
        Ok(())
    }

    /// Drop all but the newest `retain` entries, and refresh the cached oldest
    /// `seq` so a concurrent poll cannot answer `truncated` from a window that
    /// no longer exists. `retain == 0` is unbounded.
    ///
    /// `AUTOINCREMENT` keeps the `seq` counter above the deleted rows, so a
    /// later entry never collides with one a client has already consumed.
    pub fn prune_changes(&self, retain: u64) -> Result<usize> {
        if retain == 0 {
            return Ok(0);
        }
        let removed = {
            let conn = self.db.get()?;
            conn.execute(
                "DELETE FROM changes \
                   WHERE seq <= (SELECT MAX(seq) - ?1 FROM changes)",
                rusqlite::params![retain as i64],
            )?
        };
        self.refresh_changes_oldest();
        Ok(removed)
    }

    /// `PatientID` of a stored instance, for the recorder to attach to an event
    /// that carries only UIDs. `None` when the row is gone or has no patient.
    pub fn patient_id_for_sop(&self, sop_uid: &str) -> Result<Option<String>> {
        let conn = self.db.get()?;
        let found: Option<Option<String>> = conn
            .query_row(
                "SELECT patient_id FROM instances WHERE sop_instance_uid = ?1",
                rusqlite::params![sop_uid],
                |r| r.get(0),
            )
            .ok();
        Ok(found.flatten())
    }

    /// Entries with `since < seq <= head`, oldest first, at most `limit`.
    ///
    /// `head` is bound by the caller (read *before* the rows) so a change
    /// arriving mid-query cannot end up above the `last` the client is handed
    /// and be skipped on its next poll.
    pub fn query_changes(
        &self,
        since: i64,
        head: i64,
        patient: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ChangeRow>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT seq, change_type, patient_id, study_instance_uid, \
                    series_instance_uid, sop_instance_uid, recorded_at \
               FROM changes \
              WHERE seq > ?1 AND seq <= ?2 AND (?3 IS NULL OR patient_id = ?3) \
              ORDER BY seq \
              LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![since, head, patient, limit as i64],
            |row| {
                Ok(ChangeRow {
                    seq: row.get(0)?,
                    change_type: row.get(1)?,
                    patient_id: row.get(2)?,
                    study_instance_uid: row.get(3)?,
                    series_instance_uid: row.get(4)?,
                    sop_instance_uid: row.get(5)?,
                    recorded_at: row.get(6)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Distinct `PatientID`s touched in `since < seq <= head`, at most `cap + 1`
    /// so the caller can tell "exactly `cap`" from "more than `cap`".
    ///
    /// A NULL `patient_id` (an instance stored without one) collapses to the
    /// empty string so it stays visible rather than being dropped.
    pub fn query_changed_patients(
        &self,
        since: i64,
        head: i64,
        patient: Option<&str>,
        cap: usize,
    ) -> Result<Vec<String>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT COALESCE(patient_id, '') FROM changes \
              WHERE seq > ?1 AND seq <= ?2 AND (?3 IS NULL OR patient_id = ?3) \
              GROUP BY patient_id \
              LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![since, head, patient, cap.saturating_add(1) as i64],
            |row| row.get::<_, String>(0),
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Distinct `(PatientID, StudyInstanceUID, SeriesInstanceUID)` touched in
    /// `since < seq <= head`, at most `cap + 1` so the caller can tell
    /// "exactly `cap`" from "more than `cap`".
    ///
    /// The collapse level a tree-shaped client wants: it names *where* to put a
    /// marker without making the client page through one row per instance. A
    /// `Deleted` entry for a whole study has no series UID, and an instance
    /// stored without a patient has no patient ID — both stay in the result with
    /// the missing part empty, because "this study changed, series unknown" is
    /// still actionable and dropping it would hide a real change.
    pub fn query_changed_series(
        &self,
        since: i64,
        head: i64,
        patient: Option<&str>,
        cap: usize,
    ) -> Result<Vec<ChangedSeries>> {
        let conn = self.db.get()?;
        let mut stmt = conn.prepare(
            "SELECT COALESCE(patient_id, ''), \
                    COALESCE(study_instance_uid, ''), \
                    COALESCE(series_instance_uid, '') \
               FROM changes \
              WHERE seq > ?1 AND seq <= ?2 AND (?3 IS NULL OR patient_id = ?3) \
              GROUP BY patient_id, study_instance_uid, series_instance_uid \
              LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![since, head, patient, cap.saturating_add(1) as i64],
            |row| {
                Ok(ChangedSeries {
                    patient_id: row.get(0)?,
                    study_instance_uid: row.get(1)?,
                    series_instance_uid: row.get(2)?,
                })
            },
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Whether a `Lagged` marker falls in `since < seq <= head` — i.e. changes
    /// in the client's range were dropped before they reached the log.
    pub fn changes_lagged_in_range(&self, since: i64, head: i64) -> Result<bool> {
        let conn = self.db.get()?;
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM changes \
                  WHERE seq > ?1 AND seq <= ?2 AND change_type = ?3 LIMIT 1",
                rusqlite::params![since, head, CHANGE_LAGGED],
                |r| r.get(0),
            )
            .ok();
        Ok(found.is_some())
    }
}

// ── Recorder task ─────────────────────────────────────────────────────────────

/// One buffered item, keeping lag markers in sequence with the events around
/// them so a client can tell *where* the gap was.
enum Pending {
    Lagged,
    Stored(SubscriptionEvent),
}

/// Drain [`SubscriptionEvent`]s into the change log.
///
/// The events arrive one per stored instance, so a C-STORE burst would put
/// thousands of single-row commits in contention with the ingest writes that
/// matter. The task batches instead: it flushes on whichever of
/// [`FLUSH_MAX_EVENTS`] or [`FLUSH_INTERVAL`] comes first, one transaction per
/// flush.
pub fn start_change_recorder_task(
    store: std::sync::Arc<ArchiveStore>,
    mut rx: broadcast::Receiver<SubscriptionEvent>,
    retain: u64,
) {
    info!(retain, "Change recorder started");
    tokio::spawn(async move {
        loop {
            // Block until there is something to record; only then open a window.
            let mut batch = match rx.recv().await {
                Ok(event) => vec![Pending::Stored(event)],
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(skipped = n, "Change recorder lagged; recording a gap marker");
                    vec![Pending::Lagged]
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };

            let deadline = tokio::time::Instant::now() + FLUSH_INTERVAL;
            let mut closed = false;
            while batch.len() < FLUSH_MAX_EVENTS {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Err(_elapsed) => break,
                    Ok(Ok(event)) => batch.push(Pending::Stored(event)),
                    Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                        warn!(skipped = n, "Change recorder lagged; recording a gap marker");
                        batch.push(Pending::Lagged);
                    }
                    Ok(Err(broadcast::error::RecvError::Closed)) => {
                        closed = true;
                        break;
                    }
                }
            }

            let store = std::sync::Arc::clone(&store);
            tokio::task::block_in_place(|| flush_batch(&store, batch, retain));

            if closed {
                break;
            }
        }
        debug!("Change recorder stopped");
    });
}

/// Resolve each event's patient and write the whole batch in one transaction.
fn flush_batch(store: &ArchiveStore, batch: Vec<Pending>, retain: u64) {
    let entries: Vec<NewChange> = batch
        .into_iter()
        .filter(|item| !matches!(item, Pending::Stored(event) if event.patient_update))
        .map(|item| match item {
            Pending::Lagged => NewChange { change_type: CHANGE_LAGGED, ..Default::default() },
            Pending::Stored(event) => {
                // `SubscriptionEvent` carries no patient, and widening it would
                // mean parsing PatientID on the C-STORE path, which does not
                // read it today. Read it back instead: a primary-key hit on the
                // row the store just wrote. A missing row (deleted between store
                // and flush) records a NULL patient rather than dropping the
                // change.
                let patient_id = store.patient_id_for_sop(&event.sop_uid).unwrap_or(None);
                NewChange {
                    change_type: CHANGE_NEW_INSTANCE,
                    patient_id,
                    study_instance_uid: Some(event.study_uid),
                    series_instance_uid: Some(event.series_uid),
                    sop_instance_uid: Some(event.sop_uid),
                }
            }
        })
        .collect();

    let count = entries.len();
    if let Err(e) = store.record_changes(&entries) {
        warn!(error = %e, count, "Could not append to the archive change log");
        return;
    }
    debug!(count, "Change log batch recorded");

    match store.prune_changes(retain) {
        Ok(0) => {}
        Ok(removed) => debug!(removed, retain, "Change log pruned"),
        Err(e) => warn!(error = %e, "Could not prune the archive change log"),
    }
}
