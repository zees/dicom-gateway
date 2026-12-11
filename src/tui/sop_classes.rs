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
//! SOP classes the DIMSE frontend could not handle, per peer, for the admin
//! UI's SOP Classes tab — so an operator does not have to search the log.
//!
//! Two lists, each bounded: when full, the peer/class pair seen least recently
//! is dropped.

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// Peer/class pairs kept per list.
const MAX_ENTRIES: usize = 256;

/// Why the acceptor refused a presentation context.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    /// Result 3: the class is not accepted — `extra_sop_classes` fixes it.
    AbstractSyntaxNotSupported,
    /// Result 4: the class is, but none of the proposed transfer syntaxes —
    /// `compressed_transfer_syntaxes` may fix it.
    TransferSyntaxesNotSupported,
}

/// A class a peer proposed that the acceptor refused at negotiation, and why.
/// Refused for its abstract syntax, it is the list to copy into
/// `[frontend.scp] extra_sop_classes`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RefusedContext {
    pub peer_aet: String,
    pub peer_addr: String,
    pub sop_class_uid: String,
    pub reason: RefusalReason,
    pub times: u64,
    pub last_seen_unix_ms: u64,
}

/// A class a C-GET requester did not propose, so its instances could not be
/// sent back. No gateway setting can fix that: the requester has to propose it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NotOffered {
    pub peer_aet: String,
    pub sop_class_uid: String,
    pub instances: u64,
    pub last_seen_unix_ms: u64,
}

#[derive(Default)]
pub struct SopClassCounters {
    /// Least recently seen first.
    refused: Mutex<Vec<RefusedContext>>,
    not_offered: Mutex<Vec<NotOffered>>,
}

impl SopClassCounters {
    pub fn record_refused(&self, peer_aet: &str, peer_addr: &str, sop_class_uid: &str, reason: RefusalReason) {
        let now = unix_ms();
        let mut list = self.refused.lock().unwrap_or_else(|e| e.into_inner());
        let entry = match list.iter().position(|e| {
            e.peer_aet == peer_aet && e.peer_addr == peer_addr && e.sop_class_uid == sop_class_uid
                && e.reason == reason
        }) {
            Some(i) => {
                let mut entry = list.remove(i);
                entry.times += 1;
                entry.last_seen_unix_ms = now;
                entry
            }
            None => RefusedContext {
                peer_aet: peer_aet.to_string(),
                peer_addr: peer_addr.to_string(),
                sop_class_uid: sop_class_uid.to_string(),
                reason,
                times: 1,
                last_seen_unix_ms: now,
            },
        };
        push_bounded(&mut list, entry);
    }

    pub fn record_not_offered(&self, peer_aet: &str, sop_class_uid: &str) {
        let now = unix_ms();
        let mut list = self.not_offered.lock().unwrap_or_else(|e| e.into_inner());
        let entry = match list.iter().position(|e| e.peer_aet == peer_aet && e.sop_class_uid == sop_class_uid) {
            Some(i) => {
                let mut entry = list.remove(i);
                entry.instances += 1;
                entry.last_seen_unix_ms = now;
                entry
            }
            None => NotOffered {
                peer_aet: peer_aet.to_string(),
                sop_class_uid: sop_class_uid.to_string(),
                instances: 1,
                last_seen_unix_ms: now,
            },
        };
        push_bounded(&mut list, entry);
    }

    /// Most recently seen first.
    pub fn refused(&self) -> Vec<RefusedContext> {
        self.refused.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().cloned().collect()
    }

    /// Most recently seen first.
    pub fn not_offered(&self) -> Vec<NotOffered> {
        self.not_offered.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().cloned().collect()
    }
}

fn push_bounded<T>(list: &mut Vec<T>, entry: T) {
    if list.len() >= MAX_ENTRIES {
        list.remove(0);
    }
    list.push(entry);
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_refusal_counts_against_one_row() {
        let counters = SopClassCounters::default();
        let abs = RefusalReason::AbstractSyntaxNotSupported;
        counters.record_refused("MODALITY", "10.0.0.5", "1.2.3", abs);
        counters.record_refused("OTHER", "10.0.0.6", "1.2.3", abs);
        counters.record_refused("MODALITY", "10.0.0.5", "1.2.3", abs);
        let refused = counters.refused();
        assert_eq!(refused.len(), 2);
        assert_eq!((refused[0].peer_aet.as_str(), refused[0].times), ("MODALITY", 2));
    }

    #[test]
    fn a_different_reason_gets_its_own_row() {
        let counters = SopClassCounters::default();
        counters.record_refused("MODALITY", "10.0.0.5", "1.2.3", RefusalReason::AbstractSyntaxNotSupported);
        counters.record_refused("MODALITY", "10.0.0.5", "1.2.3", RefusalReason::TransferSyntaxesNotSupported);
        let refused = counters.refused();
        assert_eq!(refused.len(), 2);
        assert_eq!(refused[0].reason, RefusalReason::TransferSyntaxesNotSupported);
    }

    #[test]
    fn the_least_recently_seen_pair_is_dropped_when_full() {
        let counters = SopClassCounters::default();
        for i in 0..MAX_ENTRIES {
            counters.record_not_offered("PEER", &format!("1.2.3.{i}"));
        }
        counters.record_not_offered("PEER", "1.2.3.0"); // seen again: now the newest
        counters.record_not_offered("PEER", "1.2.3.999");
        let list = counters.not_offered();
        assert_eq!(list.len(), MAX_ENTRIES);
        assert!(list.iter().all(|e| e.sop_class_uid != "1.2.3.1"), "1.2.3.1 was seen least recently");
        assert_eq!(list[0].sop_class_uid, "1.2.3.999");
    }
}
