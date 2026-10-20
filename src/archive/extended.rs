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
//! Query keys without a column (plan 37).
//!
//! The `instances` table answers the keys it has columns for. At IMAGE level
//! every other attribute — an *extended key* — is read from the instance's
//! file the first time a query needs it and kept in `instance_attrs`, so the
//! next query on it is answered from the database. Matching on extended keys
//! is done here, in Rust, sequences included.
//!
//! Extended keys are only served when the query names one series or one
//! instance, and that rule holds whatever is cached, so a query always gets
//! the same answer. At STUDY and SERIES level nothing is read from the files:
//! a key there that the SQL cannot match on is refused, not ignored.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use dicom_core::dictionary::{DataDictionary, DataDictionaryEntry};
use dicom_core::header::Header;
use dicom_core::value::DataSetSequence;
use dicom_core::{DataElement, DicomValue, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::StandardDataDictionary;
use dicom_object::{mem::InMemElement, InMemDicomObject};
use tracing::warn;

use super::cfind::{cfind_to_archive_filters, requested_tags};
use super::response::{
    declare_charset_if_non_ascii, instance_row_to_cfind_dataset, series_row_to_cfind_dataset,
    study_row_to_cfind_dataset,
};
use super::rows::InstanceRow;
use super::ArchiveStore;
use crate::dicomweb::json::is_pixel_tag;
use crate::dimse::scp::mapping::*;
use crate::dimse::EXPLICIT_VR_LE;
use crate::error::GatewayError;

/// Largest element kept in `instance_attrs`, encoded. A larger one (an ROI
/// Contour Sequence, a VMAT Beam Sequence) is read from the file on every
/// query instead: this bounds what is stored, never what can be queried.
pub(super) const MAX_CACHED_ELEMENT: usize = 64 << 10;

/// Instances per `instance_attrs` lookup: below SQLite's oldest limit of
/// 999 parameters.
const CACHE_LOOKUP_BATCH: usize = 500;

/// The level a query runs at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QueryLevel {
    Study,
    Series,
    Image,
}

impl QueryLevel {
    /// From Query/Retrieve Level (0008,0052); anything unknown queries
    /// studies, as it always has.
    pub fn parse(level: &str) -> Self {
        match level {
            "SERIES" => QueryLevel::Series,
            "IMAGE" | "INSTANCE" => QueryLevel::Image,
            _ => QueryLevel::Study,
        }
    }

    fn name(self) -> &'static str {
        match self {
            QueryLevel::Study => "STUDY",
            QueryLevel::Series => "SERIES",
            QueryLevel::Image => "IMAGE",
        }
    }

    /// The keys this level's SQL filters on.
    fn matched_by_sql(self, tag: Tag) -> bool {
        match self {
            QueryLevel::Study => [
                TAG_PATIENT_NAME, TAG_PATIENT_ID, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_SEX,
                TAG_STUDY_DATE, TAG_STUDY_TIME, TAG_ACCESSION_NUMBER, TAG_STUDY_DESCRIPTION,
                TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_REFERRING_PHYSICIAN_NAME, TAG_MODALITY,
                TAG_MODALITIES_IN_STUDY,
            ]
            .contains(&tag),
            QueryLevel::Series => [
                TAG_STUDY_INSTANCE_UID, TAG_PATIENT_NAME, TAG_PATIENT_ID, TAG_MODALITY,
                TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER,
                TAG_SERIES_DATE, TAG_SERIES_TIME, TAG_PPS_START_DATE, TAG_PPS_START_TIME,
            ]
            .contains(&tag),
            QueryLevel::Image => [
                TAG_STUDY_INSTANCE_UID, TAG_SERIES_INSTANCE_UID, TAG_SOP_INSTANCE_UID,
                TAG_SOP_CLASS_UID, TAG_INSTANCE_NUMBER, TAG_PATIENT_ID,
            ]
            .contains(&tag),
        }
    }
}

/// The IMAGE-level keys `instance_row_to_cfind_dataset` returns from columns.
const IMAGE_COLUMN_RETURN_KEYS: &[Tag] = &[
    TAG_STUDY_INSTANCE_UID, TAG_SERIES_INSTANCE_UID, TAG_SOP_INSTANCE_UID, TAG_SOP_CLASS_UID,
    TAG_PATIENT_ID, TAG_INSTANCE_NUMBER, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_IMAGE_POSITION_PATIENT, TAG_ROWS, TAG_COLUMNS, TAG_NUMBER_OF_FRAMES, TAG_BITS_ALLOCATED,
    TAG_DOSE_TYPE, TAG_DOSE_SUMMATION_TYPE,
    TAG_DOSE_GRID_SCALING, TAG_STRUCTURE_SET_LABEL, TAG_STRUCTURE_SET_NAME,
    TAG_STRUCTURE_SET_DATE, TAG_STRUCTURE_SET_TIME, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_TIME, TAG_RT_PLAN_GEOMETRY, TAG_PLAN_INTENT, TAG_TREATMENT_SITE,
];

/// Attributes of the query model rather than of the stored instances
/// (Instance Availability, Retrieve AE Title, the related counts): nothing to
/// read from a file. Returned where a level computes them, omitted elsewhere.
const QUERY_MODEL_KEYS: &[Tag] = &[
    Tag(0x0008, 0x0054), // RetrieveAETitle
    Tag(0x0008, 0x0056), // InstanceAvailability
    Tag(0x0008, 0x0061), // ModalitiesInStudy
    Tag(0x0008, 0x0062), // SOPClassesInStudy
    Tag(0x0008, 0x1190), // RetrieveURL
    Tag(0x0020, 0x1200), // NumberOfPatientRelatedStudies
    Tag(0x0020, 0x1202), // NumberOfPatientRelatedSeries
    Tag(0x0020, 0x1204), // NumberOfPatientRelatedInstances
    Tag(0x0020, 0x1206), // NumberOfStudyRelatedSeries
    Tag(0x0020, 0x1208), // NumberOfStudyRelatedInstances
    Tag(0x0020, 0x1209), // NumberOfSeriesRelatedInstances
];

/// Keys that steer the query rather than select anything.
fn is_mechanics(tag: Tag) -> bool {
    tag == TAG_QUERY_RETRIEVE_LEVEL || tag == TAG_SPECIFIC_CHAR_SET || tag.element() == 0x0000
}

/// Bulk data: never a query key, whatever its size in a given file.
fn is_bulk_tag(tag: Tag) -> bool {
    is_pixel_tag(tag)
        || (tag.group() & 0xFF01 == 0x6000 && tag.element() == 0x3000) // Overlay Data
        || tag == Tag(0x0042, 0x0011) // Encapsulated Document
        || tag == Tag(0x5400, 0x1010) // Waveform Data
}

/// VRs whose values cannot be matched as text.
fn is_binary(vr: VR) -> bool {
    matches!(
        vr,
        VR::OB | VR::OD | VR::OF | VR::OL | VR::OV | VR::OW | VR::UN
            | VR::US | VR::SS | VR::UL | VR::SL | VR::UV | VR::SV | VR::FL | VR::FD | VR::AT
    )
}

/// The VR of a query key: as sent, or the dictionary's where the sender's
/// encoding did not carry one.
fn vr_of(elem: &InMemElement) -> VR {
    match elem.vr() {
        VR::UN => StandardDataDictionary
            .by_tag(elem.tag())
            .map(|e| e.vr().relaxed())
            .unwrap_or(VR::UN),
        vr => vr,
    }
}

/// A primitive value as text, without padding.
fn text(value: &PrimitiveValue) -> String {
    value.to_str().trim_matches(|c: char| c == ' ' || c == '\0').to_string()
}

/// Whether a query key asks for a match: a value other than `*`, or a
/// sequence holding one.
fn has_value(elem: &InMemElement) -> bool {
    match elem.value() {
        DicomValue::Sequence(seq) => seq.items().iter().any(|item| item.iter().any(has_value)),
        DicomValue::PixelSequence(_) => true,
        DicomValue::Primitive(v) => {
            let t = text(v);
            !t.is_empty() && t != "*"
        }
    }
}

fn refused(message: String) -> anyhow::Error {
    GatewayError::BadQuery(message).into()
}

// ── The identifier split ─────────────────────────────────────────────────────

/// The extended keys of an IMAGE-level query, as the query gave them.
#[derive(Default)]
pub struct ExtendedKeys {
    keys: Vec<InMemElement>,
}

impl ExtendedKeys {
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn tags(&self) -> Vec<Tag> {
        self.keys.iter().map(|e| e.tag()).collect()
    }
}

/// Split `identifier` and check it can be answered at `level`: a key the
/// level cannot match on is refused, as is an extended key without a series
/// or instance to scope it, or one that cannot be matched at all. Returns the
/// extended keys (IMAGE level only).
pub fn check_query(identifier: &InMemDicomObject, level: QueryLevel) -> Result<ExtendedKeys> {
    let mut extended = ExtendedKeys::default();
    for elem in identifier.iter() {
        let tag = elem.tag();
        if is_mechanics(tag) || level.matched_by_sql(tag) {
            continue;
        }
        let matching = has_value(elem);
        if level != QueryLevel::Image || QUERY_MODEL_KEYS.contains(&tag) {
            // Unsupported return keys are left out of the response, as PS3.4
            // allows; a match the level cannot make is refused.
            if matching {
                return Err(refused(format!("{tag} cannot be matched at {} level", level.name())));
            }
            continue;
        }
        if !matching && IMAGE_COLUMN_RETURN_KEYS.contains(&tag) {
            continue;
        }
        if is_bulk_tag(tag) {
            return Err(refused(format!("{tag} is bulk data and cannot be queried")));
        }
        check_matchable(elem, tag)?;
        extended.keys.push(elem.clone());
    }
    if let Some(first) = extended.keys.first()
        && !names_one(identifier, TAG_SERIES_INSTANCE_UID)
        && !names_one(identifier, TAG_SOP_INSTANCE_UID)
    {
        return Err(refused(format!(
            "{} needs SeriesInstanceUID or SOPInstanceUID in the query",
            first.tag()
        )));
    }
    Ok(extended)
}

/// Values only on keys that can be matched, and one item per sequence.
fn check_matchable(elem: &InMemElement, top: Tag) -> Result<()> {
    match elem.value() {
        DicomValue::Sequence(seq) => {
            if seq.items().len() > 1 {
                return Err(refused(format!("{top}: a sequence key takes one item")));
            }
            for inner in seq.items().iter().flat_map(|item| item.iter()) {
                check_matchable(inner, top)?;
            }
            Ok(())
        }
        _ if has_value(elem) && is_binary(vr_of(elem)) => Err(refused(format!(
            "{} has a binary VR and cannot be matched",
            elem.tag()
        ))),
        _ => Ok(()),
    }
}

/// Whether `tag` is in the identifier as exactly one value, no wildcards.
fn names_one(identifier: &InMemDicomObject, tag: Tag) -> bool {
    identifier
        .element(tag)
        .ok()
        .and_then(|e| e.value().primitive().map(text))
        .is_some_and(|v| !v.is_empty() && !v.contains(['*', '?', '\\']))
}

// ── Matching (PS3.4 C.2.2.2) ────────────────────────────────────────────────

/// Whether the instance's element (`None`: it has none) matches a query key.
fn matches(query: &InMemElement, stored: Option<&InMemElement>) -> bool {
    if !has_value(query) {
        return true;
    }
    let Some(stored) = stored else { return false };
    match query.value() {
        // C.2.2.2.6: any one item matches every key of the query's item.
        DicomValue::Sequence(seq) => {
            let Some(wanted) = seq.items().first() else { return true };
            stored
                .items()
                .is_some_and(|items| items.iter().any(|item| item_matches(wanted, item)))
        }
        DicomValue::Primitive(q) => {
            let Some(s) = stored.value().primitive() else { return false };
            let stored_values: Vec<String> = s
                .to_multi_str()
                .iter()
                .flat_map(|v| v.split('\\'))
                .map(|v| v.trim_matches(|c: char| c == ' ' || c == '\0').to_string())
                .filter(|v| !v.is_empty())
                .collect();
            let vr = vr_of(query);
            // Several values: a list of UIDs (C.2.2.2.2), any of which may match;
            // the same for other VRs.
            text(q)
                .split('\\')
                .any(|alt| stored_values.iter().any(|v| value_matches(alt.trim(), v, vr)))
        }
        DicomValue::PixelSequence(_) => false,
    }
}

fn item_matches(wanted: &InMemDicomObject, item: &InMemDicomObject) -> bool {
    wanted.iter().all(|q| matches(q, item.element(q.tag()).ok()))
}

fn value_matches(pattern: &str, value: &str, vr: VR) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    if matches!(vr, VR::DA | VR::TM | VR::DT)
        && let Some((start, end)) = range(pattern)
    {
        return (start.is_empty() || value >= start) && (end.is_empty() || value <= end);
    }
    if pattern.contains(['*', '?']) {
        return wildcard(pattern, value);
    }
    pattern == value
}

/// `start-end`, either side open: the same values the SQL range filter takes.
fn range(pattern: &str) -> Option<(&str, &str)> {
    if !pattern.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '.') {
        return None;
    }
    pattern.split_once('-')
}

/// `*` and `?` matching, ASCII case-insensitive as SQLite's `LIKE` is, so a
/// key gives the same answer from a column and from a file.
fn wildcard(pattern: &str, value: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let v: Vec<char> = value.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut vi) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while vi < v.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == v[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = vi;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            vi = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

// ── Response ─────────────────────────────────────────────────────────────────

/// What the response carries for a key: the instance's element, a sequence
/// cut down to the keys of the query's item; empty when the instance has none.
fn response_element(query: &InMemElement, stored: Option<&InMemElement>) -> InMemElement {
    let tag = query.tag();
    let Some(stored) = stored else {
        return if query.items().is_some() || query.vr() == VR::SQ {
            DataElement::new(tag, VR::SQ, empty_sequence())
        } else {
            DataElement::new(tag, vr_of(query), PrimitiveValue::Empty)
        };
    };
    let wanted = query.items().and_then(|items| items.first()).filter(|item| item.iter().next().is_some());
    match (wanted, stored.items()) {
        (Some(wanted), Some(items)) => {
            let items: Vec<InMemDicomObject> = items
                .iter()
                .map(|item| {
                    let mut out = InMemDicomObject::new_empty();
                    for q in wanted.iter() {
                        out.put(response_element(q, item.element(q.tag()).ok()));
                    }
                    out
                })
                .collect();
            DataElement::new(tag, VR::SQ, DataSetSequence::new(items, Length::UNDEFINED))
        }
        _ => stored.clone(),
    }
}

fn empty_sequence() -> DataSetSequence<InMemDicomObject> {
    DataSetSequence::new(Vec::new(), Length::UNDEFINED)
}

// ── The cache ────────────────────────────────────────────────────────────────

/// One element as it is kept in `instance_attrs`: alone in an Explicit VR
/// Little Endian dataset, its text in UTF-8.
fn encode_element(elem: &InMemElement) -> Result<Vec<u8>> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(TAG_SPECIFIC_CHAR_SET, VR::CS, PrimitiveValue::from("ISO_IR 192")));
    obj.put(elem.clone());
    crate::dimse::scp::pdu::encode_dataset(&obj, EXPLICIT_VR_LE)
}

fn decode_element(bytes: &[u8], tag: Tag) -> Result<InMemElement> {
    let obj = crate::dimse::scp::pdu::decode_dataset(bytes, EXPLICIT_VR_LE)?;
    Ok(obj.element(tag)?.clone())
}

/// Per instance, the extended keys known: the element, or `None` when the
/// instance has none.
type Known = HashMap<String, HashMap<Tag, Option<InMemElement>>>;

/// A cache row to write: instance, file size read, tag, encoded value.
type CacheRow = (String, i64, Tag, Option<Vec<u8>>);

/// Read the elements `tags` from an instance's file. Returns the file size
/// with them.
fn read_from_file(row: &InstanceRow, tags: &[Tag]) -> Result<(i64, HashMap<Tag, Option<InMemElement>>)> {
    let meta = crate::dicomweb::part10_read::read_metadata(Path::new(&row.file_path), &row.transfer_syntax)?;
    let size = meta.file().len() as i64;
    let read = tags.iter().map(|&tag| (tag, meta.dataset.element(tag).ok().cloned())).collect();
    Ok((size, read))
}

/// Times the parts of a query: database work and file work.
pub trait Phases {
    fn db<T>(&self, f: impl FnOnce() -> T) -> T;
    fn file<T>(&self, f: impl FnOnce() -> T) -> T;
}

/// No timing.
#[cfg(test)]
pub struct Untimed;

#[cfg(test)]
impl Phases for Untimed {
    fn db<T>(&self, f: impl FnOnce() -> T) -> T {
        f()
    }
    fn file<T>(&self, f: impl FnOnce() -> T) -> T {
        f()
    }
}

impl ArchiveStore {
    /// Drop what was read from an instance's file: its file or its index row
    /// changed. Runs on the caller's connection, inside its transaction.
    pub(super) fn forget_attrs(conn: &rusqlite::Connection, sop_instance_uid: &str) -> Result<()> {
        conn.execute(
            "DELETE FROM instance_attrs WHERE sop_instance_uid = ?1",
            rusqlite::params![sop_instance_uid],
        )?;
        Ok(())
    }

    /// Answer a C-FIND identifier at `level`: the SQL for the column keys,
    /// the files and the cache for the extended keys at IMAGE level.
    pub fn query(&self, identifier: &InMemDicomObject, level: QueryLevel, phases: &impl Phases) -> Result<Vec<InMemDicomObject>> {
        let extended = check_query(identifier, level)?;
        let filters = cfind_to_archive_filters(identifier);
        let req = requested_tags(identifier);
        // Building the response datasets from the rows is the gateway's own
        // work, not database time.
        Ok(match level {
            QueryLevel::Study => phases
                .db(|| self.find_studies(&filters))?
                .iter()
                .filter_map(|r| study_row_to_cfind_dataset(r, &req).ok())
                .collect(),
            QueryLevel::Series => phases
                .db(|| self.find_series(&filters))?
                .iter()
                .filter_map(|r| series_row_to_cfind_dataset(r, &req).ok())
                .collect(),
            QueryLevel::Image => {
                let rows = phases.db(|| self.find_instances(&filters))?;
                if extended.is_empty() {
                    rows.iter().filter_map(|r| instance_row_to_cfind_dataset(r, &req).ok()).collect()
                } else {
                    self.answer_extended(rows, &extended, &req, phases)?
                }
            }
        })
    }

    /// Fill in the extended keys of the candidate rows, from the cache or
    /// the files, keep the instances that match them, and build their
    /// responses.
    fn answer_extended(
        &self,
        rows: Vec<InstanceRow>,
        extended: &ExtendedKeys,
        req: &HashSet<Tag>,
        phases: &impl Phases,
    ) -> Result<Vec<InMemDicomObject>> {
        let tags = extended.tags();
        let mut known = phases.db(|| self.cached_attrs(&rows, &tags))?;
        let mut writes: Vec<CacheRow> = Vec::new();
        let mut unreadable: HashSet<String> = HashSet::new();
        for row in &rows {
            let have = known.entry(row.sop_instance_uid.clone()).or_default();
            if tags.iter().all(|t| have.contains_key(t)) {
                continue;
            }
            #[cfg(test)]
            self.attr_file_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (size, read) = match phases.file(|| read_from_file(row, &tags)) {
                Ok(read) => read,
                Err(e) => {
                    // A row whose file is gone is pruned at the next start.
                    warn!(sop_instance = %row.sop_instance_uid, error = %format!("{e:#}"),
                          "Cannot read archive file for an instance-level query; instance left out");
                    unreadable.insert(row.sop_instance_uid.clone());
                    continue;
                }
            };
            for (tag, elem) in read {
                if have.contains_key(&tag) {
                    continue;
                }
                match &elem {
                    None => writes.push((row.sop_instance_uid.clone(), size, tag, None)),
                    Some(e) => match encode_element(e) {
                        Ok(bytes) if bytes.len() <= MAX_CACHED_ELEMENT => {
                            writes.push((row.sop_instance_uid.clone(), size, tag, Some(bytes)));
                        }
                        // Too large to keep, or not encodable: used for this
                        // query only.
                        Ok(_) => {}
                        Err(e) => warn!(tag = %tag, error = %format!("{e:#}"), "Attribute not cached"),
                    },
                }
                have.insert(tag, elem);
            }
        }
        if !writes.is_empty() {
            phases.db(|| self.store_attrs(&writes))?;
        }

        let mut out = Vec::new();
        for row in &rows {
            if unreadable.contains(&row.sop_instance_uid) {
                continue;
            }
            let have = &known[&row.sop_instance_uid];
            let stored = |tag: Tag| have.get(&tag).and_then(Option::as_ref);
            if !extended.keys.iter().all(|q| matches(q, stored(q.tag()))) {
                continue;
            }
            let Ok(mut obj) = instance_row_to_cfind_dataset(row, req) else { continue };
            for q in &extended.keys {
                obj.put(response_element(q, stored(q.tag())));
            }
            declare_charset_if_non_ascii(&mut obj);
            out.push(obj);
        }
        Ok(out)
    }

    /// The cached `tags` of `rows`, where they were read from the file the
    /// instance has now.
    fn cached_attrs(&self, rows: &[InstanceRow], tags: &[Tag]) -> Result<Known> {
        // Only rows with a known size can be checked against what was cached.
        let sizes: HashMap<&str, i64> = rows
            .iter()
            .filter_map(|r| r.file_size.map(|size| (r.sop_instance_uid.as_str(), size)))
            .collect();
        let mut known = Known::new();
        if sizes.is_empty() || tags.is_empty() {
            return Ok(known);
        }
        let tag_list = tags.iter().map(|t| tag_key(*t).to_string()).collect::<Vec<_>>().join(",");
        let sops: Vec<&str> = sizes.keys().copied().collect();
        let conn = self.db.get()?;
        // One query per batch of instances, not per instance: a series has
        // hundreds. The batch stays under SQLite's parameter limit.
        for batch in sops.chunks(CACHE_LOOKUP_BATCH) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let mut stmt = conn.prepare(&format!(
                "SELECT sop_instance_uid, tag, value, file_size FROM instance_attrs \
                 WHERE tag IN ({tag_list}) AND sop_instance_uid IN ({placeholders})"
            ))?;
            let mut cached = stmt.query(rusqlite::params_from_iter(batch.iter()))?;
            while let Some(c) = cached.next()? {
                let sop: String = c.get(0)?;
                let key: u32 = c.get(1)?;
                let size: i64 = c.get(3)?;
                if sizes.get(sop.as_str()) != Some(&size) {
                    continue;
                }
                let tag = Tag((key >> 16) as u16, key as u16);
                let value: Option<Vec<u8>> = c.get(2)?;
                match value.map(|bytes| decode_element(&bytes, tag)).transpose() {
                    Ok(elem) => {
                        known.entry(sop).or_default().insert(tag, elem);
                    }
                    // Unreadable: read from the file again and replaced.
                    Err(e) => warn!(tag = %tag, error = %format!("{e:#}"), "Cached attribute unreadable"),
                }
            }
        }
        Ok(known)
    }

    /// Keep what was read, in one transaction. A row is only written while
    /// the instance still has the file it was read from, so a store or a
    /// patient change in between is not overwritten with old values.
    fn store_attrs(&self, writes: &[CacheRow]) -> Result<()> {
        let conn = self.db.get()?;
        let tx = conn.unchecked_transaction()?;
        {
            // Rows indexed before sizes were recorded get theirs now, so the
            // cache rows can be checked against it.
            let mut size = tx.prepare_cached(
                "UPDATE instances SET file_size = ?2 WHERE sop_instance_uid = ?1 AND file_size IS NULL",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO instance_attrs (sop_instance_uid, tag, value, file_size) \
                 SELECT ?1, ?2, ?3, ?4 WHERE EXISTS \
                 (SELECT 1 FROM instances WHERE sop_instance_uid = ?1 AND file_size = ?4)",
            )?;
            for (sop, file_size, tag, value) in writes {
                size.execute(rusqlite::params![sop, file_size])?;
                insert.execute(rusqlite::params![sop, tag_key(*tag), value, file_size])?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

fn tag_key(tag: Tag) -> u32 {
    (u32::from(tag.group()) << 16) | u32::from(tag.element())
}

#[cfg(test)]
#[path = "extended_tests.rs"]
mod tests;
