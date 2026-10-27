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
//! Retention and chain verification of the audit repository (plan 44 A4).
//!
//! On startup the newest [`STARTUP_CHECK`] records are verified; the admin
//! page can verify the whole chain. A daily task deletes what is older than
//! `retain_days`. A broken chain is an `error!`, a Security Alert in the
//! repository itself, and a banner on the admin page.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use tracing::{error, info, warn};

use super::store::{AuditRepo, Verified};
use crate::audit::event::{Actor, AlertKind, AlertSubject, AuditEvent, AuditSink, EventKind, Outcome};

/// Records checked when the gateway starts.
pub const STARTUP_CHECK: i64 = 1000;
const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// One chain check, as the admin page shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// When it ran, ms since epoch.
    pub at: i64,
    /// From the anchor (`true`) or only the newest records.
    pub full: bool,
    pub checked: u64,
    pub last_seq: Option<i64>,
    /// Where the chain broke, and why.
    pub broken_at: Option<i64>,
    pub reason: Option<String>,
}

/// The open repository and what is known about its chain.
pub struct AuditLog {
    pub repo: Arc<AuditRepo>,
    pub path: PathBuf,
    last_check: Mutex<Option<Check>>,
}

impl AuditLog {
    pub fn new(repo: Arc<AuditRepo>, path: PathBuf) -> Self {
        AuditLog { repo, path, last_check: Mutex::new(None) }
    }

    /// Verify the whole chain, or only the newest [`STARTUP_CHECK`] records.
    /// Blocking; the result is kept for [`AuditLog::last_check`].
    pub fn verify(&self, full: bool) -> Result<Check> {
        let from = if full {
            None
        } else {
            self.repo.head_seq()?.map(|head| (head - STARTUP_CHECK + 1).max(1))
        };
        let Verified { checked, last_seq, broken } = self.repo.verify(from)?;
        let check = Check {
            at: chrono::Utc::now().timestamp_millis(),
            full,
            checked,
            last_seq,
            broken_at: broken.as_ref().map(|b| b.seq),
            reason: broken.map(|b| b.reason),
        };
        *self.last_check.lock().unwrap_or_else(|e| e.into_inner()) = Some(check.clone());
        Ok(check)
    }

    pub fn last_check(&self) -> Option<Check> {
        self.last_check.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Report a broken chain: in the log, and as a Security Alert into the
    /// repository itself, after the break, so the alert is on a sound chain.
    pub fn report(&self, check: &Check, sink: &AuditSink, reporter: &Actor) {
        let Some(seq) = check.broken_at else { return };
        let reason = check.reason.as_deref().unwrap_or("unknown");
        error!(db = %self.path.display(), seq, reason, "Audit repository chain is broken: records were changed or removed");
        sink.emit(AuditEvent::now(EventKind::SecurityAlert {
            kind: AlertKind::UseOfRestrictedFunction,
            outcome: Outcome::MajorFailure,
            reporter: reporter.clone(),
            performer: None,
            subject: AlertSubject::Uri(self.path.display().to_string()),
            detail: format!("audit chain broken at record {seq}: {reason}"),
        }));
    }
}

/// Verify the newest records now, then prune once a day. Runs until aborted.
pub async fn maintain(log: Arc<AuditLog>, retain_days: u64, sink: AuditSink, gateway: Actor) {
    let startup = Arc::clone(&log);
    match tokio::task::spawn_blocking(move || startup.verify(false)).await {
        Ok(Ok(check)) if check.broken_at.is_some() => log.report(&check, &sink, &gateway),
        Ok(Ok(check)) => info!(checked = check.checked, "Audit repository chain verified"),
        Ok(Err(e)) => warn!(error = %format!("{e:#}"), "Audit repository chain could not be verified"),
        Err(e) => warn!(error = %e, "Audit repository check failed"),
    }
    if retain_days == 0 {
        return;
    }
    let mut daily = tokio::time::interval(PRUNE_EVERY);
    loop {
        daily.tick().await;
        let cutoff = chrono::Utc::now().timestamp_millis() - retain_days as i64 * DAY_MS;
        let repo = Arc::clone(&log.repo);
        match tokio::task::spawn_blocking(move || repo.prune(cutoff)).await {
            Ok(Ok(0)) => {}
            Ok(Ok(pruned)) => {
                info!(pruned, retain_days, "Audit records past their retention deleted");
                sink.emit(AuditEvent::now(EventKind::AuditLogUsed {
                    outcome: Outcome::Success,
                    user: gateway.clone(),
                    log_uri: format!("{}#pruned={pruned};older-than-days={retain_days}", log.path.display()),
                }));
            }
            Ok(Err(e)) => warn!(error = %format!("{e:#}"), "Audit retention could not be applied"),
            Err(e) => warn!(error = %e, "Audit retention task failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::repo::Incoming;

    fn log_with(n: usize) -> (tempfile::TempDir, AuditLog) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        let repo = Arc::new(AuditRepo::open(&path, 65536).unwrap());
        repo.insert((0..n).map(|i| Incoming::local(format!("<13>1 - h a - X - {i}").into_bytes())).collect()).unwrap();
        (dir, AuditLog::new(repo, path))
    }

    #[test]
    fn startup_check_covers_the_newest_records_only() {
        let (_dir, log) = log_with(1200);
        let quick = log.verify(false).unwrap();
        assert_eq!((quick.checked, quick.last_seq, quick.full), (1000, Some(1200), false));
        let full = log.verify(true).unwrap();
        assert_eq!(full.checked, 1200);
        assert_eq!(log.last_check(), Some(full));
    }

    #[test]
    fn a_broken_chain_is_reported_into_the_repository() {
        let (_dir, log) = log_with(5);
        rusqlite::Connection::open(&log.path)
            .unwrap()
            .execute("UPDATE records SET raw = X'00' WHERE seq = 3", [])
            .unwrap();
        let check = log.verify(true).unwrap();
        assert_eq!(check.broken_at, Some(3));

        let (sink, mut rx) = AuditSink::channel(4);
        log.report(&check, &sink, &Actor::process("gw".into()));
        let EventKind::SecurityAlert { outcome, detail, .. } = rx.try_recv().unwrap().kind else { panic!() };
        assert_eq!(outcome, Outcome::MajorFailure);
        assert!(detail.contains("record 3"), "{detail}");
    }

    #[test]
    fn an_empty_log_verifies() {
        let (_dir, log) = log_with(0);
        assert_eq!(log.verify(false).unwrap().checked, 0);
    }
}
