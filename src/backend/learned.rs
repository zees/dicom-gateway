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
//! Storage SOP classes the DIMSE backend learned its PACS holds.
//!
//! A C-GET that does not know what the requester can receive proposes a base
//! list: the built-in storage classes, then `[dimse_client] extra_sop_classes`,
//! then the classes learned here. An instance of a class outside that list
//! cannot be sent back; when the PACS reports it failed, the backend finds the
//! missing instances, fetches them on an association proposing their classes,
//! and records those classes here so the next retrieve proposes them up front.
//!
//! The set is small — the room the association has left after the built-in and
//! configured lists — and the least recently needed class goes first when it is
//! full. It is kept per PACS in `learned-sop-classes.json` in the instance
//! directory, so a restart does not bring the recovery cost back.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::DimseClientConfig;

/// File name in the instance directory.
pub const FILE_NAME: &str = "learned-sop-classes.json";

const FILE_VERSION: u32 = 1;

/// Recoveries kept for the dashboard.
const MAX_RECOVERIES: usize = 100;

/// A delivery refreshes a learned class's `last_needed` on disk at most this
/// often, so an ordinary retrieve does not rewrite the file.
const NEEDED_REFRESH_SECS: u64 = 3600;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LearnedEntry {
    pub uid: String,
    /// Seconds since the unix epoch.
    pub first_learned: u64,
    pub last_needed: u64,
    /// Recoveries that fetched instances of this class.
    pub recoveries: u64,
    /// Instances of this class those recoveries fetched.
    pub instances: u64,
}

/// One recovery pass, for the dashboard's *Recent recoveries*.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecoveryRecord {
    pub unix_ms: u64,
    /// The most specific UID of the retrieve's scope.
    pub scope_uid: String,
    /// Instances the PACS holds for the scope that did not arrive.
    pub missing: u64,
    /// Classes of those instances the first association had not proposed.
    pub unproposed_classes: Vec<String>,
    pub recovered: u64,
    pub still_failed: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LearnedFile {
    version: u32,
    #[serde(default)]
    backends: BTreeMap<String, Vec<LearnedEntry>>,
}

#[derive(Default)]
struct Inner {
    /// This backend's entries, most recently needed first.
    entries: Vec<LearnedEntry>,
    /// Entries of other backend identities, written back unchanged.
    others: BTreeMap<String, Vec<LearnedEntry>>,
    /// Newest last.
    recoveries: VecDeque<RecoveryRecord>,
}

pub struct LearnedClasses {
    identity: String,
    path: Option<PathBuf>,
    capacity: usize,
    inner: Mutex<Inner>,
}

impl LearnedClasses {
    /// The key a PACS's classes are kept under: called AE, host and port.
    pub fn identity(cfg: &DimseClientConfig) -> String {
        format!("{}@{}:{}", cfg.called_ae_title.trim(), cfg.host.trim(), cfg.port)
    }

    /// The file for an instance whose config lives in `instance_dir`.
    pub fn path_in(instance_dir: &Path) -> PathBuf {
        instance_dir.join(FILE_NAME)
    }

    /// A set that is never written anywhere.
    pub fn in_memory(identity: impl Into<String>, capacity: usize) -> Self {
        Self { identity: identity.into(), path: None, capacity, inner: Mutex::new(Inner::default()) }
    }

    /// Load `identity`'s classes from `path`. A missing file starts empty; an
    /// unreadable one starts empty with a warning and is rewritten on the next
    /// change. Neither stops the instance from starting.
    pub fn load(path: PathBuf, identity: impl Into<String>, capacity: usize) -> Self {
        let identity = identity.into();
        let mut file = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<LearnedFile>(&bytes) {
                Ok(file) if file.version == FILE_VERSION => file,
                Ok(file) => {
                    warn!(path = %path.display(), version = file.version,
                          "Learned SOP classes file has an unknown version; starting empty");
                    LearnedFile::default()
                }
                Err(e) => {
                    warn!(path = %path.display(), error = %e,
                          "Learned SOP classes file is unreadable; starting empty");
                    LearnedFile::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => LearnedFile::default(),
            Err(e) => {
                warn!(path = %path.display(), error = %e,
                      "Cannot read the learned SOP classes file; starting empty");
                LearnedFile::default()
            }
        };

        let mut entries = file.backends.remove(&identity).unwrap_or_default();
        entries.sort_by_key(|e| std::cmp::Reverse(e.last_needed));
        if entries.len() > capacity {
            // The configured list grew into the room the learned classes had.
            // Dropped from memory now, from the file on the next change.
            let dropped: Vec<String> = entries.drain(capacity..).map(|e| e.uid).collect();
            warn!(capacity, dropped = %dropped.join(", "),
                  "More learned SOP classes than places left; least recently needed not proposed");
        }
        if !entries.is_empty() {
            info!(identity = %identity, learned = entries.len(), capacity,
                  "Loaded learned SOP classes");
        }

        Self {
            identity,
            path: Some(path),
            capacity,
            inner: Mutex::new(Inner { entries, others: file.backends, recoveries: VecDeque::new() }),
        }
    }

    /// Places the learned classes may take.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Learned classes, most recently needed first.
    pub fn classes(&self) -> Vec<String> {
        self.lock().entries.iter().map(|e| e.uid.clone()).collect()
    }

    pub fn entries(&self) -> Vec<LearnedEntry> {
        self.lock().entries.clone()
    }

    pub fn contains(&self, uid: &str) -> bool {
        self.lock().entries.iter().any(|e| e.uid == uid)
    }

    /// A recovery fetched `instances` instances of `uid`: learn the class, or
    /// count the recovery against it. Evicts the least recently needed class
    /// when full.
    pub fn learn(&self, uid: &str, instances: u64) {
        if self.capacity == 0 {
            warn!(sop_class = uid, "No place left to learn a SOP class; list it in [dimse_client] extra_sop_classes");
            return;
        }
        let now = unix_secs();
        let mut inner = self.lock();
        let entry = match inner.entries.iter().position(|e| e.uid == uid) {
            Some(i) => {
                let mut entry = inner.entries.remove(i);
                entry.last_needed = now;
                entry.recoveries += 1;
                entry.instances += instances;
                entry
            }
            None => {
                if inner.entries.len() >= self.capacity
                    && let Some(evicted) = inner.entries.pop()
                {
                    info!(sop_class = %evicted.uid, "Forgot the least recently needed learned SOP class to make room");
                }
                info!(sop_class = uid, identity = %self.identity, "Learned SOP class; proposed up front from now on");
                LearnedEntry { uid: uid.to_string(), first_learned: now, last_needed: now, recoveries: 1, instances }
            }
        };
        inner.entries.insert(0, entry);
        self.persist(&inner);
    }

    /// An instance of `uid` arrived on a base-list association. Keeps a class
    /// in use from being evicted, without a write per retrieve.
    pub fn needed(&self, uid: &str) {
        let now = unix_secs();
        let mut inner = self.lock();
        let Some(i) = inner.entries.iter().position(|e| e.uid == uid) else { return };
        if now.saturating_sub(inner.entries[i].last_needed) < NEEDED_REFRESH_SECS {
            return;
        }
        let mut entry = inner.entries.remove(i);
        entry.last_needed = now;
        inner.entries.insert(0, entry);
        self.persist(&inner);
    }

    /// Remove `uid` from memory and file. Returns whether it was learned.
    pub fn forget(&self, uid: &str) -> bool {
        let mut inner = self.lock();
        let before = inner.entries.len();
        inner.entries.retain(|e| e.uid != uid);
        if inner.entries.len() == before {
            return false;
        }
        self.persist(&inner);
        true
    }

    pub fn record_recovery(&self, record: RecoveryRecord) {
        let mut inner = self.lock();
        if inner.recoveries.len() >= MAX_RECOVERIES {
            inner.recoveries.pop_front();
        }
        inner.recoveries.push_back(record);
    }

    /// Recent recoveries, newest first.
    pub fn recoveries(&self) -> Vec<RecoveryRecord> {
        self.lock().recoveries.iter().rev().cloned().collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Write the whole file — other identities included — as a temporary file
    /// renamed over the old one. Called with the lock held, so writes land in
    /// the order the changes were made.
    fn persist(&self, inner: &Inner) {
        let Some(path) = &self.path else { return };
        let mut backends = inner.others.clone();
        if !inner.entries.is_empty() {
            backends.insert(self.identity.clone(), inner.entries.clone());
        }
        let file = LearnedFile { version: FILE_VERSION, backends };
        let result = serde_json::to_vec_pretty(&file)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                let tmp = path.with_extension("json.tmp");
                std::fs::write(&tmp, bytes)?;
                std::fs::rename(&tmp, path)
            });
        if let Err(e) = result {
            warn!(path = %path.display(), error = %e, "Cannot write the learned SOP classes file");
        }
    }
}

fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1.2.826.0.1.3680043.2.1234.5.1";
    const B: &str = "1.2.826.0.1.3680043.2.1234.5.2";
    const C: &str = "1.2.826.0.1.3680043.2.1234.5.3";

    #[test]
    fn a_learned_class_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = LearnedClasses::path_in(dir.path());
        LearnedClasses::load(path.clone(), "PACS@host:104", 5).learn(A, 3);

        let reloaded = LearnedClasses::load(path, "PACS@host:104", 5);
        let entries = reloaded.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0].uid.as_str(), entries[0].recoveries, entries[0].instances), (A, 1, 3));
    }

    #[test]
    fn another_backends_classes_are_neither_loaded_nor_lost() {
        let dir = tempfile::tempdir().unwrap();
        let path = LearnedClasses::path_in(dir.path());
        LearnedClasses::load(path.clone(), "OLD@host:104", 5).learn(A, 1);

        let other = LearnedClasses::load(path.clone(), "NEW@host:104", 5);
        assert!(other.classes().is_empty());
        other.learn(B, 1);

        assert_eq!(LearnedClasses::load(path, "OLD@host:104", 5).classes(), [A]);
    }

    #[test]
    fn a_corrupt_file_starts_empty_and_is_rewritten_on_the_next_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = LearnedClasses::path_in(dir.path());
        std::fs::write(&path, b"{ not json").unwrap();

        let learned = LearnedClasses::load(path.clone(), "PACS@host:104", 5);
        assert!(learned.classes().is_empty());
        learned.learn(A, 1);
        assert_eq!(LearnedClasses::load(path, "PACS@host:104", 5).classes(), [A]);
    }

    #[test]
    fn forget_removes_the_class_from_memory_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = LearnedClasses::path_in(dir.path());
        let learned = LearnedClasses::load(path.clone(), "PACS@host:104", 5);
        learned.learn(A, 1);
        learned.learn(B, 1);
        assert!(learned.forget(A));
        assert!(!learned.forget(A));
        assert_eq!(learned.classes(), [B]);
        assert_eq!(LearnedClasses::load(path, "PACS@host:104", 5).classes(), [B]);
    }

    #[test]
    fn the_least_recently_needed_class_is_evicted_when_full() {
        let learned = LearnedClasses::in_memory("PACS@host:104", 2);
        learned.learn(A, 1);
        learned.learn(B, 1);
        learned.learn(A, 1); // A needed again: B is now the oldest
        learned.learn(C, 1);
        assert_eq!(learned.classes(), [C, A]);
    }

    #[test]
    fn loading_more_classes_than_places_keeps_the_most_recently_needed() {
        let dir = tempfile::tempdir().unwrap();
        let path = LearnedClasses::path_in(dir.path());
        let file = serde_json::json!({
            "version": 1,
            "backends": { "PACS@host:104": [
                { "uid": A, "first_learned": 1, "last_needed": 10, "recoveries": 1, "instances": 1 },
                { "uid": B, "first_learned": 1, "last_needed": 30, "recoveries": 1, "instances": 1 },
                { "uid": C, "first_learned": 1, "last_needed": 20, "recoveries": 1, "instances": 1 },
            ]}
        });
        std::fs::write(&path, file.to_string()).unwrap();
        assert_eq!(LearnedClasses::load(path, "PACS@host:104", 2).classes(), [B, C]);
    }
}
