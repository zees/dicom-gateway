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
//! Storage presentation contexts proposed on outbound associations.
//!
//! An A-ASSOCIATE-RQ carries at most 128 presentation contexts: each needs an
//! odd ID from 1 to 255. dicom-ul numbers them `2 * i + 1` without a check, so
//! the 129th silently reuses ID 1. Every outbound association that proposes
//! storage contexts builds them here, which keeps it under the ceiling by
//! construction.

use dicom_ul::ClientAssociationOptions;
use tracing::warn;

use crate::dimse::{EXPLICIT_VR_LE, IMPLICIT_VR_LE, RT_SOP_CLASSES};

/// Presentation contexts one association can carry (PS3.8 §9.3.2.2).
pub const MAX_PRESENTATION_CONTEXTS: usize = 128;

/// Transfer syntaxes to offer for receiving `sop_class`, most preferred first.
///
/// The SCP takes the first offered syntax it supports, so the order decides
/// what arrives. RT objects are offered Implicit VR LE only: attributes such as
/// DVH Data can exceed Explicit VR's 16-bit length limit, and RT objects are
/// commonly stored implicit, so asking for explicit would make the PACS
/// transcode — slowly, and not always successfully. DICOM Browser negotiates
/// the same way.
pub fn storage_transfer_syntaxes(sop_class: &str) -> &'static [&'static str] {
    if RT_SOP_CLASSES.contains(&sop_class) {
        &[IMPLICIT_VR_LE]
    } else {
        &[EXPLICIT_VR_LE, IMPLICIT_VR_LE]
    }
}

#[derive(Debug, Clone)]
struct Entry {
    sop_class: String,
    transfer_syntaxes: Vec<String>,
}

/// Storage presentation contexts for one outbound association: ordered,
/// deduplicated, and never more than the association has room for.
#[derive(Debug, Clone)]
pub struct StorageContexts {
    service_contexts: usize,
    entries: Vec<Entry>,
    /// Classes refused for lack of room, in the order they were offered.
    left_out: Vec<String>,
    /// Whether a C-GET association also proposes Study Root FIND.
    find: bool,
}

impl StorageContexts {
    /// Room left once the association's own service contexts are counted
    /// (Study Root GET, or none for C-STORE).
    pub fn new(service_contexts: usize) -> Self {
        Self { service_contexts, entries: Vec::new(), left_out: Vec::new(), find: false }
    }

    /// Also propose Study Root FIND, if a context is left for it, so a
    /// retrieve's inventory C-FIND can run on its C-GET association instead
    /// of one of its own. Called before the storage classes are added, it
    /// takes its place from them.
    pub fn with_find(mut self) -> Self {
        if !self.find && self.remaining() > 0 {
            self.service_contexts += 1;
            self.find = true;
        }
        self
    }

    /// Whether Study Root FIND is proposed beside the storage classes.
    pub fn proposes_find(&self) -> bool {
        self.find
    }

    /// Propose `sop_class` with `transfer_syntaxes`. A class already proposed
    /// keeps its one context and gains any syntax it did not have. Returns
    /// `false` when the association is full and the class was left out.
    pub fn add(&mut self, sop_class: &str, transfer_syntaxes: &[&str]) -> bool {
        let sop_class = sop_class.trim();
        if sop_class.is_empty() {
            return true;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.sop_class == sop_class) {
            merge_syntaxes(&mut entry.transfer_syntaxes, transfer_syntaxes);
            return true;
        }
        self.push(sop_class, transfer_syntaxes)
    }

    /// Propose `sop_class` for receiving, with the transfer syntaxes of
    /// [`storage_transfer_syntaxes`].
    pub fn add_class(&mut self, sop_class: &str) -> bool {
        self.add(sop_class, storage_transfer_syntaxes(sop_class.trim()))
    }

    /// Propose `sop_class` with `transfer_syntaxes` as a context of its own,
    /// even when the class already has one with a different preferred syntax.
    ///
    /// For sending: instances of one class stored in different syntaxes each
    /// get a context in their own syntax, so none of them has to be transcoded.
    pub fn add_distinct(&mut self, sop_class: &str, transfer_syntaxes: &[&str]) -> bool {
        let sop_class = sop_class.trim();
        if sop_class.is_empty() {
            return true;
        }
        let preferred = transfer_syntaxes.first().map(|ts| ts.trim());
        let same = |e: &Entry| {
            e.sop_class == sop_class && e.transfer_syntaxes.first().map(String::as_str) == preferred
        };
        if let Some(entry) = self.entries.iter_mut().find(|e| same(e)) {
            merge_syntaxes(&mut entry.transfer_syntaxes, transfer_syntaxes);
            return true;
        }
        self.push(sop_class, transfer_syntaxes)
    }

    fn push(&mut self, sop_class: &str, transfer_syntaxes: &[&str]) -> bool {
        if self.remaining() == 0 {
            if !self.left_out.iter().any(|c| c == sop_class) {
                self.left_out.push(sop_class.to_string());
            }
            return false;
        }
        let mut syntaxes = Vec::new();
        merge_syntaxes(&mut syntaxes, transfer_syntaxes);
        self.entries.push(Entry { sop_class: sop_class.to_string(), transfer_syntaxes: syntaxes });
        true
    }

    /// Study Root GET beside every built-in storage class.
    #[cfg(test)]
    pub fn built_in() -> Self {
        let mut contexts = Self::new(1);
        for class in crate::dimse::STORAGE_SOP_CLASSES {
            contexts.add_class(class);
        }
        contexts
    }

    /// Every context the association proposes, service contexts included.
    pub fn total(&self) -> usize {
        self.service_contexts + self.entries.len()
    }

    /// Storage contexts that still fit.
    pub fn remaining(&self) -> usize {
        MAX_PRESENTATION_CONTEXTS.saturating_sub(self.total())
    }

    pub fn contains(&self, sop_class: &str) -> bool {
        let sop_class = sop_class.trim();
        self.entries.iter().any(|e| e.sop_class == sop_class)
    }

    /// Distinct proposed classes, in proposal order.
    pub fn classes(&self) -> Vec<&str> {
        let mut classes: Vec<&str> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            if !classes.contains(&entry.sop_class.as_str()) {
                classes.push(&entry.sop_class);
            }
        }
        classes
    }

    /// Classes that did not fit.
    #[cfg(test)]
    pub fn left_out(&self) -> &[String] {
        &self.left_out
    }

    /// Add the storage contexts to `opts`, warning about any class left out.
    pub fn apply<'a>(&self, mut opts: ClientAssociationOptions<'a>) -> ClientAssociationOptions<'a> {
        if !self.left_out.is_empty() {
            warn!(
                proposed = self.total(),
                left_out = self.left_out.len(),
                classes = %self.left_out.join(", "),
                "Presentation context limit reached; SOP classes not proposed"
            );
        }
        for entry in &self.entries {
            opts = opts.with_presentation_context(
                entry.sop_class.clone(),
                entry.transfer_syntaxes.clone(),
            );
        }
        opts
    }

    /// Ask for the SCP role on every proposed class, for a C-GET association:
    /// the PACS sends the instances back as C-STORE requests, and an SCP may
    /// refuse to without the role selection (PS3.7 D.3.3.4; dcmqrscp does).
    pub fn apply_scp_roles<'a>(&self, mut opts: ClientAssociationOptions<'a>) -> ClientAssociationOptions<'a> {
        for entry in &self.entries {
            opts = opts.with_role_selection(entry.sop_class.clone(), false, true);
        }
        opts
    }
}

fn merge_syntaxes(into: &mut Vec<String>, syntaxes: &[&str]) {
    for ts in syntaxes {
        let ts = ts.trim();
        if !ts.is_empty() && !into.iter().any(|t| t == ts) {
            into.push(ts.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dimse::STORAGE_SOP_CLASSES;

    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";
    const RT_DOSE: &str = "1.2.840.10008.5.1.4.1.1.481.2";

    #[test]
    fn a_class_proposed_twice_keeps_one_context() {
        let mut contexts = StorageContexts::new(1);
        assert!(contexts.add(CT, &[IMPLICIT_VR_LE]));
        assert!(contexts.add(CT, &[EXPLICIT_VR_LE, IMPLICIT_VR_LE]));
        assert!(contexts.add_class(&format!(" {CT} ")));
        assert_eq!((contexts.entries.len(), contexts.total()), (1, 2));
        assert_eq!(contexts.entries[0].transfer_syntaxes, [IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    }

    #[test]
    fn rt_classes_are_received_implicit_only() {
        let mut contexts = StorageContexts::new(0);
        contexts.add_class(RT_DOSE);
        contexts.add_class(CT);
        assert_eq!(contexts.entries[0].transfer_syntaxes, [IMPLICIT_VR_LE]);
        assert_eq!(contexts.entries[1].transfer_syntaxes, [EXPLICIT_VR_LE, IMPLICIT_VR_LE]);
    }

    #[test]
    fn distinct_preferred_syntaxes_of_one_class_get_contexts_of_their_own() {
        let mut contexts = StorageContexts::new(0);
        contexts.add_distinct(CT, &[IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
        contexts.add_distinct(CT, &[EXPLICIT_VR_LE, EXPLICIT_VR_LE]);
        contexts.add_distinct(CT, &[IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
        assert_eq!(contexts.entries.len(), 2);
        assert_eq!(contexts.entries[1].transfer_syntaxes, [EXPLICIT_VR_LE]);
        assert_eq!(contexts.classes(), [CT]);
    }

    #[test]
    fn the_128th_storage_class_beside_study_root_get_is_refused() {
        let mut contexts = StorageContexts::new(1);
        for i in 0..127 {
            assert!(contexts.add_class(&format!("1.2.3.{i}")), "class {i} must fit");
        }
        assert_eq!(contexts.total(), MAX_PRESENTATION_CONTEXTS);
        assert!(!contexts.add_class("1.2.3.999"));
        assert!(contexts.add_class("1.2.3.5"), "a class already proposed still fits");
        assert_eq!(contexts.left_out(), ["1.2.3.999"]);
        assert!(!contexts.contains("1.2.3.999"));
    }

    #[test]
    fn the_built_in_list_fits_beside_study_root_get() {
        let mut contexts = StorageContexts::new(1);
        for class in STORAGE_SOP_CLASSES {
            assert!(contexts.add_class(class), "{class} must fit");
        }
        assert!(contexts.left_out().is_empty());
        assert!(contexts.remaining() > 0, "room is left for configured and learned classes");
    }

    #[test]
    fn applied_contexts_never_exceed_the_ceiling() {
        let mut contexts = StorageContexts::new(1);
        for i in 0..300 {
            contexts.add_class(&format!("1.2.3.{i}"));
        }
        let opts = contexts.apply(ClientAssociationOptions::new());
        // The options type does not expose its list; the builder's own count
        // is what `apply` hands over, one context per entry.
        drop(opts);
        assert_eq!(contexts.total(), MAX_PRESENTATION_CONTEXTS);
        assert_eq!(contexts.left_out().len(), 300 - 127);
    }
}
