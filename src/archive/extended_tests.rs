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
//! Instance-level queries on attributes without a column (plan 37), on a
//! temporary archive: one study with three RT Doses in one series (two
//! referencing structure set `ss.1`, one `ss.2`) and an RT Structure Set.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_core::value::DataSetSequence;
use dicom_object::InMemDicomObject;
use tempfile::TempDir;

use super::*;
use crate::archive::{
    extract_instance_metadata, DeleteScope, PatientOpKind, PatientOpRequest, PatientValues, ARCHIVE_INDEXED_TAGS,
};
use crate::dimse::scp::pdu::{encode_dataset, read_sparse_dataset};

const EXPLICIT: &str = "1.2.840.10008.1.2.1";
const RT_DOSE: &str = "1.2.840.10008.5.1.4.1.1.481.2";
const RT_STRUCT: &str = "1.2.840.10008.5.1.4.1.1.481.3";
const STUDY: &str = "1.9";
const DOSES: &str = "1.9.1";
const STRUCTS: &str = "1.9.2";

const REF_SS_SEQ: Tag = Tag(0x300C, 0x0060);
const REF_PLAN_SEQ: Tag = Tag(0x300C, 0x0002);
const REF_SOP_CLASS: Tag = Tag(0x0008, 0x1150);
const REF_SOP_INSTANCE: Tag = Tag(0x0008, 0x1155);
const ROI_CONTOUR_SEQ: Tag = Tag(0x3006, 0x0039);
const CONTOUR_SEQ: Tag = Tag(0x3006, 0x0040);
const CONTOUR_DATA: Tag = Tag(0x3006, 0x0050);
const INSTITUTION_NAME: Tag = Tag(0x0008, 0x0080);
const BITS_ALLOCATED: Tag = Tag(0x0028, 0x0100);
const NUMBER_OF_FRAMES: Tag = Tag(0x0028, 0x0008);

fn text(tag: Tag, vr: VR, value: &str) -> InMemElement {
    DataElement::new(tag, vr, PrimitiveValue::from(value))
}

fn empty(tag: Tag, vr: VR) -> InMemElement {
    DataElement::new(tag, vr, PrimitiveValue::Empty)
}

fn seq(tag: Tag, items: Vec<InMemDicomObject>) -> InMemElement {
    DataElement::new(tag, VR::SQ, DataSetSequence::new(items, Length::UNDEFINED))
}

fn item(elems: Vec<InMemElement>) -> InMemDicomObject {
    InMemDicomObject::from_element_iter(elems)
}

fn base(sop: &str, class: &str, series: &str) -> InMemDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(text(TAG_SOP_CLASS_UID, VR::UI, class));
    obj.put(text(TAG_SOP_INSTANCE_UID, VR::UI, sop));
    obj.put(text(TAG_STUDY_INSTANCE_UID, VR::UI, STUDY));
    obj.put(text(TAG_SERIES_INSTANCE_UID, VR::UI, series));
    obj.put(text(TAG_PATIENT_NAME, VR::PN, "Doe^Jane"));
    obj.put(text(TAG_PATIENT_ID, VR::LO, "P1"));
    obj.put(text(TAG_MODALITY, VR::CS, "RTDOSE"));
    obj
}

/// An RT Dose referencing structure set `ss`, and plan `plan` if given.
fn dose(sop: &str, ss: &str, plan: Option<&str>) -> InMemDicomObject {
    let mut obj = base(sop, RT_DOSE, DOSES);
    obj.put(seq(REF_SS_SEQ, vec![item(vec![
        text(REF_SOP_CLASS, VR::UI, RT_STRUCT),
        text(REF_SOP_INSTANCE, VR::UI, ss),
    ])]));
    if let Some(plan) = plan {
        obj.put(seq(REF_PLAN_SEQ, vec![item(vec![text(REF_SOP_INSTANCE, VR::UI, plan)])]));
    }
    obj.put(DataElement::new(BITS_ALLOCATED, VR::US, PrimitiveValue::from(32u16)));
    obj.put(text(NUMBER_OF_FRAMES, VR::IS, "4"));
    obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OW, PrimitiveValue::from(vec![7u8; 2048])));
    obj
}

/// An RT Structure Set whose ROI Contour Sequence is larger than the cache
/// keeps.
fn structure_set() -> InMemDicomObject {
    let mut obj = base("ss.1", RT_STRUCT, STRUCTS);
    obj.put(text(TAG_MODALITY, VR::CS, "RTSTRUCT"));
    // Many contours of a few hundred points, as a real one has: over the
    // cap together, each a valid DS on its own.
    let points = vec!["1.5"; 300].join("\\");
    let contours = (0..100)
        .map(|_| item(vec![DataElement::new(CONTOUR_DATA, VR::DS, PrimitiveValue::from(points.as_str()))]))
        .collect();
    obj.put(seq(ROI_CONTOUR_SEQ, vec![item(vec![seq(CONTOUR_SEQ, contours)])]));
    obj
}

fn put(store: &ArchiveStore, obj: &InMemDicomObject) {
    let bytes = encode_dataset(obj, EXPLICIT).unwrap();
    let sparse = read_sparse_dataset(&bytes, EXPLICIT, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE).unwrap();
    let meta = extract_instance_metadata(&sparse).unwrap();
    store.store_instance(&bytes, EXPLICIT, &meta).unwrap();
}

fn seeded() -> (ArchiveStore, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    put(&store, &dose("dose.1", "ss.1", Some("plan.1")));
    put(&store, &dose("dose.2", "ss.1", None));
    put(&store, &dose("dose.3", "ss.2", None));
    put(&store, &structure_set());
    (store, dir)
}

/// An IMAGE-level identifier: study and series UIDs, plus `keys`.
fn image_query(series: Option<&str>, keys: Vec<InMemElement>) -> InMemDicomObject {
    let mut id = InMemDicomObject::new_empty();
    id.put(text(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "IMAGE"));
    id.put(text(TAG_STUDY_INSTANCE_UID, VR::UI, STUDY));
    match series {
        Some(series) => id.put(text(TAG_SERIES_INSTANCE_UID, VR::UI, series)),
        None => id.put(empty(TAG_SERIES_INSTANCE_UID, VR::UI)),
    };
    id.put(empty(TAG_SOP_INSTANCE_UID, VR::UI));
    for key in keys {
        id.put(key);
    }
    id
}

/// The references-ss.1 query of the plan's verification step 1.
fn references(ss: &str) -> InMemElement {
    seq(REF_SS_SEQ, vec![item(vec![text(REF_SOP_INSTANCE, VR::UI, ss)])])
}

fn run(store: &ArchiveStore, id: &InMemDicomObject, level: QueryLevel) -> Result<Vec<InMemDicomObject>> {
    store.query(id, level, &Untimed)
}

fn sops(results: &[InMemDicomObject]) -> Vec<String> {
    let mut sops: Vec<String> = results
        .iter()
        .map(|r| r.element(TAG_SOP_INSTANCE_UID).unwrap().to_str().unwrap().trim_end_matches('\0').to_string())
        .collect();
    sops.sort();
    sops
}

fn reads(store: &ArchiveStore) -> usize {
    store.attr_file_reads.load(Ordering::Relaxed)
}

fn cache_rows(store: &ArchiveStore, sop: &str) -> i64 {
    store
        .db
        .get()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM instance_attrs WHERE sop_instance_uid = ?1", [sop], |r| r.get(0))
        .unwrap()
}

fn refusal(result: Result<Vec<InMemDicomObject>>) -> String {
    let error = result.expect_err("the query is refused");
    GatewayError::bad_query(&error).expect("refused as a bad query").to_string()
}

// ── Matching on a sequence, and the cache ───────────────────────────────────

#[test]
fn a_sequence_key_matches_and_returns_only_the_asked_item_keys() {
    let (store, _dir) = seeded();
    let results = run(&store, &image_query(Some(DOSES), vec![references("ss.1")]), QueryLevel::Image).unwrap();
    assert_eq!(sops(&results), ["dose.1", "dose.2"]);
    for r in &results {
        let items = r.element(REF_SS_SEQ).unwrap().items().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].iter().count(), 1, "only Referenced SOP Instance UID is returned");
        assert_eq!(items[0].element(REF_SOP_INSTANCE).unwrap().to_str().unwrap().trim_end_matches('\0'), "ss.1");
    }
    assert_eq!(reads(&store), 3, "each dose file is read once");
}

#[test]
fn the_same_query_again_reads_no_file() {
    let (store, _dir) = seeded();
    let query = image_query(Some(DOSES), vec![references("ss.1")]);
    let first = run(&store, &query, QueryLevel::Image).unwrap();
    let read = reads(&store);
    let second = run(&store, &query, QueryLevel::Image).unwrap();
    assert_eq!(sops(&first), sops(&second));
    assert_eq!(reads(&store), read, "answered from instance_attrs");
}

#[test]
fn an_empty_sequence_key_returns_every_item_whole() {
    let (store, _dir) = seeded();
    let results = run(&store, &image_query(Some(DOSES), vec![seq(REF_SS_SEQ, vec![])]), QueryLevel::Image).unwrap();
    assert_eq!(sops(&results), ["dose.1", "dose.2", "dose.3"]);
    for r in &results {
        let items = r.element(REF_SS_SEQ).unwrap().items().unwrap();
        assert_eq!(items[0].iter().count(), 2, "the item as stored");
    }
}

#[test]
fn an_attribute_an_instance_lacks_matches_no_value_and_returns_empty() {
    let (store, _dir) = seeded();
    let on_plan = seq(REF_PLAN_SEQ, vec![item(vec![text(REF_SOP_INSTANCE, VR::UI, "plan.1")])]);
    let matched = run(&store, &image_query(Some(DOSES), vec![on_plan]), QueryLevel::Image).unwrap();
    assert_eq!(sops(&matched), ["dose.1"]);

    let read = reads(&store);
    let returned = run(&store, &image_query(Some(DOSES), vec![seq(REF_PLAN_SEQ, vec![])]), QueryLevel::Image).unwrap();
    assert_eq!(returned.len(), 3);
    assert_eq!(reads(&store), read, "absence is cached too");
    let without: Vec<_> = returned
        .iter()
        .filter(|r| r.element(REF_PLAN_SEQ).unwrap().items().unwrap().is_empty())
        .collect();
    assert_eq!(without.len(), 2);
}

#[test]
fn patient_attributes_at_image_level_are_read_from_the_file_and_cached() {
    let (store, _dir) = seeded();
    let query = image_query(Some(DOSES), vec![text(TAG_PATIENT_NAME, VR::PN, "doe*")]);
    assert_eq!(run(&store, &query, QueryLevel::Image).unwrap().len(), 3, "wildcards ignore case, as LIKE does");
    assert_eq!(cache_rows(&store, "dose.1"), 1);
    let none = image_query(Some(DOSES), vec![text(TAG_PATIENT_NAME, VR::PN, "Roe*")]);
    assert!(run(&store, &none, QueryLevel::Image).unwrap().is_empty());
}

#[test]
fn the_qido_rs_default_return_keys_come_from_columns() {
    let (store, _dir) = seeded();
    let keys = vec![empty(BITS_ALLOCATED, VR::US), empty(NUMBER_OF_FRAMES, VR::IS)];
    let results = run(&store, &image_query(Some(DOSES), keys), QueryLevel::Image).unwrap();
    assert_eq!(results.len(), 3);
    for r in &results {
        assert_eq!(r.element(BITS_ALLOCATED).unwrap().to_int::<u16>().unwrap(), 32);
        assert_eq!(r.element(NUMBER_OF_FRAMES).unwrap().to_str().unwrap().trim(), "4");
    }
    assert_eq!(reads(&store), 0, "no file is read for them");
}

#[test]
fn many_instances_are_looked_up_in_the_cache_in_batches() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    let count = CACHE_LOOKUP_BATCH + 20;
    for i in 0..count {
        put(&store, &dose(&format!("dose.{i}"), "ss.1", None));
    }
    let query = image_query(Some(DOSES), vec![references("ss.1")]);
    assert_eq!(run(&store, &query, QueryLevel::Image).unwrap().len(), count);
    assert_eq!(reads(&store), count);
    assert_eq!(run(&store, &query, QueryLevel::Image).unwrap().len(), count);
    assert_eq!(reads(&store), count, "every instance found in the cache, across batches");
}

#[test]
fn an_element_over_the_cap_is_returned_whole_but_not_cached() {
    let (store, _dir) = seeded();
    let query = image_query(Some(STRUCTS), vec![seq(ROI_CONTOUR_SEQ, vec![])]);
    let results = run(&store, &query, QueryLevel::Image).unwrap();
    let contours = results[0].element(ROI_CONTOUR_SEQ).unwrap().items().unwrap()[0]
        .element(CONTOUR_SEQ).unwrap().items().unwrap();
    assert_eq!(contours.len(), 100, "returned in full");
    assert_eq!(contours[99].element(CONTOUR_DATA).unwrap().to_multi_str().unwrap().len(), 300);
    assert_eq!(cache_rows(&store, "ss.1"), 0);
    run(&store, &query, QueryLevel::Image).unwrap();
    assert_eq!(reads(&store), 2, "read from the file again");
}

#[test]
fn non_ascii_text_in_a_cached_sequence_round_trips() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    let mut obj = dose("dose.u", "ss.1", None);
    obj.put(text(TAG_SPECIFIC_CHAR_SET, VR::CS, "ISO_IR 192"));
    let operator = Tag(0x0008, 0x1070);
    let physician_seq = Tag(0x0008, 0x1052);
    obj.put(seq(physician_seq, vec![item(vec![text(operator, VR::PN, "Müller^Hans")])]));
    put(&store, &obj);
    let query = image_query(Some(DOSES), vec![seq(physician_seq, vec![])]);
    for _ in 0..2 {
        let results = run(&store, &query, QueryLevel::Image).unwrap();
        let name = results[0].element(physician_seq).unwrap().items().unwrap()[0]
            .element(operator).unwrap().to_str().unwrap().to_string();
        assert_eq!(name.trim(), "Müller^Hans");
        assert_eq!(results[0].element(TAG_SPECIFIC_CHAR_SET).unwrap().to_str().unwrap(), "ISO_IR 192");
    }
    assert_eq!(reads(&store), 1, "the second answer came from the cache");
}

// ── The scope rule ───────────────────────────────────────────────────────────

#[test]
fn extended_keys_need_a_series_or_an_instance_whatever_is_cached() {
    let (store, _dir) = seeded();
    run(&store, &image_query(Some(DOSES), vec![references("ss.1")]), QueryLevel::Image).unwrap();
    let message = refusal(run(&store, &image_query(None, vec![references("ss.1")]), QueryLevel::Image));
    assert_eq!(message, "(300C,0060) needs SeriesInstanceUID or SOPInstanceUID in the query");
}

#[test]
fn a_wildcard_series_does_not_scope_the_query() {
    let (store, _dir) = seeded();
    refusal(run(&store, &image_query(Some("1.9.*"), vec![references("ss.1")]), QueryLevel::Image));
}

#[test]
fn an_instance_uid_scopes_the_query() {
    let (store, _dir) = seeded();
    let mut query = image_query(None, vec![references("ss.1")]);
    query.put(text(TAG_SOP_INSTANCE_UID, VR::UI, "dose.2"));
    assert_eq!(sops(&run(&store, &query, QueryLevel::Image).unwrap()), ["dose.2"]);
}

#[test]
fn column_keys_need_no_scope() {
    let (store, _dir) = seeded();
    let query = image_query(None, vec![empty(TAG_INSTANCE_NUMBER, VR::IS), empty(TAG_PATIENT_ID, VR::LO)]);
    let results = run(&store, &query, QueryLevel::Image).unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(results[0].element(TAG_PATIENT_ID).unwrap().to_str().unwrap(), "P1");
    assert_eq!(reads(&store), 0);
}

#[test]
fn bulk_and_binary_keys_are_refused() {
    let (store, _dir) = seeded();
    let pixels = refusal(run(&store, &image_query(Some(DOSES), vec![empty(Tag(0x7FE0, 0x0010), VR::OW)]), QueryLevel::Image));
    assert_eq!(pixels, "(7FE0,0010) is bulk data and cannot be queried");
    let bits = DataElement::new(BITS_ALLOCATED, VR::US, PrimitiveValue::from(32u16));
    let binary = refusal(run(&store, &image_query(Some(DOSES), vec![bits]), QueryLevel::Image));
    assert!(binary.contains("binary VR"), "{binary}");
}

// ── STUDY and SERIES level ───────────────────────────────────────────────────

#[test]
fn a_study_key_without_a_column_is_refused_as_a_match_but_omitted_as_a_return_key() {
    let (store, _dir) = seeded();
    let mut query = InMemDicomObject::new_empty();
    query.put(text(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    query.put(text(INSTITUTION_NAME, VR::LO, "X*"));
    assert_eq!(refusal(run(&store, &query, QueryLevel::Study)), "(0008,0080) cannot be matched at STUDY level");

    let mut query = InMemDicomObject::new_empty();
    query.put(text(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    query.put(empty(INSTITUTION_NAME, VR::LO));
    query.put(empty(Tag(0x0008, 0x0056), VR::CS));
    query.put(empty(Tag(0x0020, 0x1208), VR::IS));
    let results = run(&store, &query, QueryLevel::Study).unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].element(INSTITUTION_NAME).is_err(), "unsupported return keys are left out");
}

#[test]
fn referring_physician_and_pps_start_are_matching_keys() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    for (sop, study, doctor, date) in [("a.1", "s.a", "Smith^Ann", "20260105"), ("b.1", "s.b", "Jones^Bo", "20251201")] {
        let mut obj = base(sop, RT_DOSE, &format!("{study}.1"));
        obj.put(text(TAG_STUDY_INSTANCE_UID, VR::UI, study));
        obj.put(text(TAG_REFERRING_PHYSICIAN_NAME, VR::PN, doctor));
        obj.put(text(TAG_PPS_START_DATE, VR::DA, date));
        obj.put(text(TAG_PPS_START_TIME, VR::TM, "080000"));
        put(&store, &obj);
    }
    let mut studies = InMemDicomObject::new_empty();
    studies.put(text(TAG_REFERRING_PHYSICIAN_NAME, VR::PN, "Smith*"));
    let found = run(&store, &studies, QueryLevel::Study).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].element(TAG_REFERRING_PHYSICIAN_NAME).unwrap().to_str().unwrap(), "Smith^Ann");

    let mut series = InMemDicomObject::new_empty();
    series.put(text(TAG_PPS_START_DATE, VR::DA, "20260101-"));
    series.put(empty(TAG_PPS_START_TIME, VR::TM));
    let found = run(&store, &series, QueryLevel::Series).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].element(TAG_SERIES_INSTANCE_UID).unwrap().to_str().unwrap().trim_end_matches('\0'), "s.a.1");
    assert_eq!(found[0].element(TAG_PPS_START_TIME).unwrap().to_str().unwrap(), "080000");
}

#[test]
fn the_backfill_fills_older_rows_once() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    let mut obj = base("old.1", RT_DOSE, DOSES);
    obj.put(text(TAG_REFERRING_PHYSICIAN_NAME, VR::PN, "Smith^Ann"));
    obj.put(DataElement::new(BITS_ALLOCATED, VR::US, PrimitiveValue::from(16u16)));
    put(&store, &obj);
    let unread = || {
        let conn = store.db.get().unwrap();
        conn.execute_batch(
            "UPDATE instances SET referring_physician_name = NULL, pps_start_date = NULL, pps_start_time = NULL, \
             number_of_frames = NULL, bits_allocated = NULL",
        )
        .unwrap();
    };
    let column = |c: &str| -> Option<String> {
        store.db.get().unwrap().query_row(&format!("SELECT {c} FROM instances"), [], |r| r.get(0)).unwrap()
    };
    unread();
    store.db.get().unwrap().execute_batch("PRAGMA user_version = 1").unwrap();
    store.backfill_columns().unwrap();
    assert_eq!(column("referring_physician_name").as_deref(), Some("Smith^Ann"));
    assert_eq!(column("pps_start_date").as_deref(), Some(""), "absent: '' rather than NULL");
    assert_eq!(column("bits_allocated").as_deref(), Some("16"));
    assert_eq!(column("number_of_frames").as_deref(), Some(""));

    unread();
    store.backfill_columns().unwrap();
    assert_eq!(column("referring_physician_name"), None, "runs once per database");
}

#[test]
fn a_database_with_the_matching_keys_gets_the_image_keys_filled_in() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    put(&store, &dose("old.1", "ss.1", None));
    store
        .db
        .get()
        .unwrap()
        .execute_batch("UPDATE instances SET number_of_frames = NULL, bits_allocated = NULL; PRAGMA user_version = 2")
        .unwrap();
    store.backfill_columns().unwrap();
    let (frames, bits): (String, String) = store
        .db
        .get()
        .unwrap()
        .query_row("SELECT number_of_frames, bits_allocated FROM instances", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap();
    assert_eq!((frames.as_str(), bits.as_str()), ("4", "32"));
}

// ── Invalidation ─────────────────────────────────────────────────────────────

#[test]
fn indexing_an_instance_again_drops_its_cached_attributes() {
    let (store, _dir) = seeded();
    let query = image_query(Some(DOSES), vec![references("ss.1")]);
    run(&store, &query, QueryLevel::Image).unwrap();
    assert!(cache_rows(&store, "dose.3") > 0);

    // The file changes under the gateway and is indexed again, as the
    // startup reconcile does.
    let path = store.get_instance("dose.3").unwrap()[0].file_path.clone();
    let bytes = encode_dataset(&dose("dose.3", "ss.1", None), EXPLICIT).unwrap();
    let header = crate::dicomweb::part10::part10_header(RT_DOSE, "dose.3", EXPLICIT).unwrap();
    std::fs::write(&path, [header, bytes].concat()).unwrap();
    store.index_existing_file(&path).unwrap();
    assert_eq!(cache_rows(&store, "dose.3"), 0);

    assert_eq!(sops(&run(&store, &query, QueryLevel::Image).unwrap()), ["dose.1", "dose.2", "dose.3"]);
}

#[test]
fn deleting_an_instance_drops_its_cached_attributes() {
    let (store, _dir) = seeded();
    run(&store, &image_query(Some(DOSES), vec![references("ss.1")]), QueryLevel::Image).unwrap();
    let scope = DeleteScope::Instance { study_uid: STUDY, series_uid: DOSES, sop_uid: "dose.1" };
    assert_eq!(store.delete_scope(&scope).unwrap(), 1);
    assert_eq!(cache_rows(&store, "dose.1"), 0);
    assert!(cache_rows(&store, "dose.2") > 0);
}

#[test]
fn a_patient_change_drops_the_cached_attributes_of_its_instances() {
    let dir = TempDir::new().unwrap();
    let store = Arc::new(ArchiveStore::open(dir.path().to_path_buf()).unwrap());
    put(&store, &dose("dose.1", "ss.1", None));
    run(&store, &image_query(Some(DOSES), vec![text(TAG_PATIENT_NAME, VR::PN, "Doe*")]), QueryLevel::Image).unwrap();
    assert_eq!(cache_rows(&store, "dose.1"), 1);

    let request = PatientOpRequest {
        kind: PatientOpKind::Correct,
        studies: vec![STUDY.to_string()],
        values: PatientValues {
            patient_name: Some("Roe^Rita".into()),
            patient_id: Some("P1".into()),
            issuer_of_patient_id: None,
            patient_birth_date: None,
            patient_sex: None,
        },
        add_other_id: false,
        summary: serde_json::json!({}),
        requested_by: "test".into(),
        modifying_system: "DICOM Gateway test".into(),
    };
    store.begin_patient_op(request).unwrap().run();
    assert_eq!(cache_rows(&store, "dose.1"), 0);
    let renamed = image_query(Some(DOSES), vec![text(TAG_PATIENT_NAME, VR::PN, "Roe*")]);
    assert_eq!(run(&store, &renamed, QueryLevel::Image).unwrap().len(), 1);
}

// ── Matching rules ───────────────────────────────────────────────────────────

#[test]
fn single_value_wildcard_range_and_uid_list_matching() {
    let stored = |vr, v: &str| text(Tag(0x0008, 0x0020), vr, v);
    let q = |vr, v: &str| text(Tag(0x0008, 0x0020), vr, v);
    assert!(matches(&q(VR::DA, "20260101-20261231"), Some(&stored(VR::DA, "20260615"))));
    assert!(!matches(&q(VR::DA, "-20251231"), Some(&stored(VR::DA, "20260615"))));
    assert!(matches(&q(VR::DA, "20260101-"), Some(&stored(VR::DA, "20260101"))));
    assert!(matches(&q(VR::LO, "AB?D*"), Some(&stored(VR::LO, "abcdef"))));
    assert!(!matches(&q(VR::LO, "ABCD"), Some(&stored(VR::LO, "abcd"))), "single values are exact");
    assert!(matches(&q(VR::UI, "1.2\\1.3"), Some(&stored(VR::UI, "1.3"))));
    assert!(!matches(&q(VR::UI, "1.2\\1.3"), Some(&stored(VR::UI, "1.4"))));
    assert!(!matches(&q(VR::LO, "X"), None), "a value never matches an absent attribute");
    assert!(matches(&q(VR::LO, "*"), None), "universal matching");
    assert!(matches(&q(VR::CS, "B"), Some(&stored(VR::CS, "A\\B"))), "any value of a multi-valued attribute");
}

#[test]
fn sequence_matching_needs_one_item_matching_every_key() {
    let stored = seq(REF_SS_SEQ, vec![
        item(vec![text(REF_SOP_CLASS, VR::UI, "c.1"), text(REF_SOP_INSTANCE, VR::UI, "i.1")]),
        item(vec![text(REF_SOP_CLASS, VR::UI, "c.2"), text(REF_SOP_INSTANCE, VR::UI, "i.2")]),
    ]);
    let query = |class: &str, sop: &str| {
        seq(REF_SS_SEQ, vec![item(vec![text(REF_SOP_CLASS, VR::UI, class), text(REF_SOP_INSTANCE, VR::UI, sop)])])
    };
    assert!(matches(&query("c.2", "i.2"), Some(&stored)));
    assert!(!matches(&query("c.1", "i.2"), Some(&stored)), "both keys in the same item");
}

#[test]
fn a_sequence_key_takes_one_item() {
    let two = seq(REF_SS_SEQ, vec![item(vec![]), item(vec![])]);
    let error = check_query(&image_query(Some(DOSES), vec![two]), QueryLevel::Image).err().unwrap();
    assert!(GatewayError::bad_query(&error).unwrap().contains("one item"));
}
