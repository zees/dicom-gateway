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
//! Patient operations end to end on a temporary archive.

use super::*;
use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_object::InMemDicomObject;
use tempfile::TempDir;

use crate::archive::{extract_instance_metadata, ARCHIVE_INDEXED_TAGS};
use crate::backend::Stored;
use crate::dimse::scp::mapping::TAG_TREATMENT_SITE;
use crate::dimse::scp::pdu::{encode_dataset, read_sparse_dataset};

const EXPLICIT: &str = "1.2.840.10008.1.2.1";
const SOP_CLASS: &str = "1.2.840.10008.5.1.4.1.1.2";

fn open(dir: &TempDir) -> Arc<ArchiveStore> {
    Arc::new(ArchiveStore::open(dir.path().to_path_buf()).unwrap())
}

fn text(tag: Tag, vr: VR, value: &str) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::from(value))
}

fn instance(sop: &str, study: &str, name: &str, id: &str) -> Vec<u8> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(text(Tag(0x0008, 0x0016), VR::UI, SOP_CLASS));
    obj.put(text(Tag(0x0008, 0x0018), VR::UI, sop));
    obj.put(text(TAG_PATIENT_NAME, VR::PN, name));
    obj.put(text(TAG_PATIENT_ID, VR::LO, id));
    obj.put(text(TAG_PATIENT_BIRTH_DATE, VR::DA, "19700101"));
    obj.put(text(TAG_PATIENT_SEX, VR::CS, "O"));
    obj.put(text(Tag(0x0020, 0x000D), VR::UI, study));
    obj.put(text(Tag(0x0020, 0x000E), VR::UI, &format!("{study}.1")));
    obj.put(DataElement::new(Tag(0x7FE0, 0x0010), VR::OW, PrimitiveValue::from(vec![1u8; 512])));
    encode_dataset(&obj, EXPLICIT).unwrap()
}

fn store(store: &ArchiveStore, bytes: &[u8]) -> Stored {
    let obj = read_sparse_dataset(bytes, EXPLICIT, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE).unwrap();
    let meta = extract_instance_metadata(&obj).unwrap();
    store.store_instance(bytes, EXPLICIT, &meta).unwrap()
}

/// TMP1 has two studies of two instances each; REAL has one study.
fn seed(s: &ArchiveStore) {
    for (study, n) in [("1.1", 2), ("1.2", 2)] {
        for i in 0..n {
            store(s, &instance(&format!("{study}.1.{i}"), study, "UNKNOWN^TRAUMA", "TMP1"));
        }
    }
    store(s, &instance("2.1.1.0", "2.1", "MUELLER^HANS", "REAL"));
}

fn request(kind: PatientOpKind, studies: &[&str], values: PatientValues) -> PatientOpRequest {
    PatientOpRequest {
        kind,
        studies: studies.iter().map(|s| s.to_string()).collect(),
        values,
        add_other_id: true,
        summary: serde_json::json!({}),
        requested_by: "op".into(),
        modifying_system: "DICOM Gateway test".into(),
    }
}

fn real_values() -> PatientValues {
    PatientValues {
        patient_name: Some("MUELLER^HANS".into()),
        patient_id: Some("REAL".into()),
        issuer_of_patient_id: Some("HOSP".into()),
        patient_birth_date: Some("19600505".into()),
        patient_sex: Some("M".into()),
    }
}

fn file_of(s: &ArchiveStore, sop: &str) -> InMemDicomObject {
    let row = &s.get_instance(sop).unwrap()[0];
    let view = FileView::open(&row.file_path, &row.transfer_syntax).unwrap();
    let bytes = std::fs::read(&row.file_path).unwrap();
    let (_, offset) = super::super::part10::parse_part10_header(&bytes).unwrap();
    super::super::modify::decode_dataset(&bytes[offset..], &view.transfer_syntax).unwrap()
}

fn str_of(obj: &InMemDicomObject, tag: Tag) -> String {
    obj.element(tag).map(|e| e.to_str().unwrap().trim().to_string()).unwrap_or_default()
}

fn trace_items(obj: &InMemDicomObject) -> usize {
    obj.element(super::super::modify::TAG_ORIGINAL_ATTRIBUTES_SEQUENCE)
        .map(|e| e.items().unwrap().len())
        .unwrap_or(0)
}

#[test]
fn merge_rewrites_files_and_index_and_undo_restores_them() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    seed(&s);
    assert_eq!(s.list_patients(None).unwrap().len(), 2);

    let preview = s.preview_patient_op(&["1.1".into(), "1.2".into()]).unwrap();
    assert_eq!((preview.studies, preview.instances, preview.current.len()), (2, 4, 1));

    let job = s.begin_patient_op(request(PatientOpKind::Merge, &["1.1", "1.2", "2.1"], real_values())).unwrap();
    let outcome = job.run();
    assert_eq!(outcome.studies.len(), 3, "REAL's own study gains the issuer, so it changes too");

    let patients = s.list_patients(None).unwrap();
    assert_eq!(patients.len(), 1);
    assert_eq!(patients[0].patient_id, "REAL");
    assert_eq!(patients[0].studies, 3);
    assert_eq!(patients[0].issuers, vec!["HOSP".to_string()]);
    assert!(!patients[0].inconsistent);

    let obj = file_of(&s, "1.1.1.0");
    assert_eq!(str_of(&obj, TAG_PATIENT_NAME), "MUELLER^HANS");
    assert_eq!(str_of(&obj, TAG_ISSUER_OF_PATIENT_ID), "HOSP");
    let others = obj.element(TAG_OTHER_PATIENT_IDS_SEQUENCE).unwrap().items().unwrap();
    assert_eq!(others.len(), 1);
    assert_eq!(str_of(&others[0], TAG_PATIENT_ID), "TMP1");
    assert_eq!(str_of(&others[0], TAG_TYPE_OF_PATIENT_ID), "TEXT");
    assert_eq!(trace_items(&obj), 1);

    let op = s.patient_op(outcome.op_id).unwrap().unwrap();
    assert_eq!((op.state.as_str(), op.changed, op.failed), ("done", 5, 0));
    assert!(op.can_undo);

    let undo = s.begin_undo(op.id, "op", "DICOM Gateway test").unwrap().run();
    let patients = s.list_patients(None).unwrap();
    assert_eq!(patients.len(), 2, "undo brings both patients back");
    let obj = file_of(&s, "1.1.1.0");
    assert_eq!(str_of(&obj, TAG_PATIENT_NAME), "UNKNOWN^TRAUMA");
    assert_eq!(str_of(&obj, TAG_PATIENT_ID), "TMP1");
    assert!(obj.element(TAG_ISSUER_OF_PATIENT_ID).is_err(), "an issuer that was absent is removed again");
    assert!(obj.element(TAG_OTHER_PATIENT_IDS_SEQUENCE).is_err());
    assert_eq!(trace_items(&obj), 2, "the undo is a recorded change too");

    let op = s.patient_op(op.id).unwrap().unwrap();
    assert_eq!(op.undone_by, Some(undo.op_id));
    assert!(!op.can_undo);
}

#[test]
fn a_later_change_blocks_undo_until_it_is_undone() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    seed(&s);
    let name = |n: &str| PatientValues { patient_name: Some(n.into()), ..Default::default() };
    let first = s.begin_patient_op(request(PatientOpKind::Correct, &["2.1"], name("B^B"))).unwrap().run();
    let second = s.begin_patient_op(request(PatientOpKind::Correct, &["2.1"], name("C^C"))).unwrap().run();

    assert!(!s.patient_op(first.op_id).unwrap().unwrap().can_undo);
    assert!(s.begin_undo(first.op_id, "op", "x").is_err());

    s.begin_undo(second.op_id, "op", "x").unwrap().run();
    assert_eq!(str_of(&file_of(&s, "2.1.1.0"), TAG_PATIENT_NAME), "B^B");
    assert!(s.patient_op(first.op_id).unwrap().unwrap().can_undo, "the undone pair no longer blocks");
    s.begin_undo(first.op_id, "op", "x").unwrap().run();
    let obj = file_of(&s, "2.1.1.0");
    assert_eq!(str_of(&obj, TAG_PATIENT_NAME), "MUELLER^HANS");
    assert_eq!(trace_items(&obj), 4);
}

#[test]
fn a_resent_instance_does_not_overwrite_the_correction() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    seed(&s);
    s.begin_patient_op(request(PatientOpKind::Merge, &["1.1"], real_values())).unwrap().run();
    let original = instance("1.1.1.0", "1.1", "UNKNOWN^TRAUMA", "TMP1");
    assert_eq!(store(&s, &original), Stored::AlreadyStored);
    assert_eq!(str_of(&file_of(&s, "1.1.1.0"), TAG_PATIENT_ID), "REAL");
}

#[test]
fn corrections_survive_a_database_rebuild() {
    let dir = TempDir::new().unwrap();
    {
        let s = open(&dir);
        seed(&s);
        s.begin_patient_op(request(PatientOpKind::Merge, &["1.1", "1.2"], real_values())).unwrap().run();
        s.checkpoint();
    }
    for name in ["archive.db", "archive.db-wal", "archive.db-shm"] {
        let _ = std::fs::remove_file(dir.path().join(name));
    }
    let s = open(&dir);
    s.reconcile_with_filesystem().unwrap();
    let patients = s.list_patients(None).unwrap();
    assert_eq!(patients.len(), 1);
    assert_eq!(patients[0].patient_id, "REAL");
    assert_eq!(patients[0].instances, 5);
}

#[test]
fn only_one_operation_runs_at_a_time() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    seed(&s);
    let job = s.begin_patient_op(request(PatientOpKind::Merge, &["1.1"], real_values())).unwrap();
    let err = s.begin_patient_op(request(PatientOpKind::Merge, &["1.2"], real_values())).err().unwrap();
    assert!(err.downcast_ref::<PatientOpBusy>().is_some());
    job.run();
    assert!(s.begin_patient_op(request(PatientOpKind::Merge, &["1.2"], real_values())).is_ok());
}

#[test]
fn a_non_ascii_name_declares_utf8_in_a_file_without_a_character_set() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    seed(&s);
    let values = PatientValues { patient_name: Some("MÜLLER^JÖRG".into()), ..Default::default() };
    s.begin_patient_op(request(PatientOpKind::Correct, &["2.1"], values)).unwrap().run();
    let obj = file_of(&s, "2.1.1.0");
    assert_eq!(str_of(&obj, TAG_SPECIFIC_CHARACTER_SET), "ISO_IR 192");
    assert_eq!(str_of(&obj, TAG_PATIENT_NAME), "MÜLLER^JÖRG");
    assert_eq!(s.list_patients(Some("REAL")).unwrap()[0].names, vec!["MÜLLER^JÖRG".to_string()]);
}

#[test]
fn an_interrupted_operation_is_marked_failed_and_can_be_resumed() {
    let dir = TempDir::new().unwrap();
    let op_id = {
        let s = open(&dir);
        seed(&s);
        // Started but never run: what a crash right after the start leaves.
        let job = s.begin_patient_op(request(PatientOpKind::Merge, &["1.1", "1.2"], real_values())).unwrap();
        job.op_id()
    };
    let s = open(&dir);
    let op = s.patient_op(op_id).unwrap().unwrap();
    assert_eq!(op.state, "failed");
    s.begin_resume(op_id, "x").unwrap().run();
    let op = s.patient_op(op_id).unwrap().unwrap();
    assert_eq!((op.state.as_str(), op.changed), ("done", 4));
    assert_eq!(s.list_patients(None).unwrap().len(), 1);
}

#[test]
fn the_change_feed_names_the_old_and_the_new_patient() {
    let dir = TempDir::new().unwrap();
    let s = open(&dir);
    s.set_changes_enabled(true);
    seed(&s);
    s.begin_patient_op(request(PatientOpKind::Move, &["1.1"], real_values())).unwrap().run();
    let head = s.changes_head().unwrap();
    let rows = s.query_changes(0, head, None, 100).unwrap();
    let mut ids: Vec<_> = rows
        .iter()
        .filter(|r| r.change_type == CHANGE_PATIENT_UPDATED)
        .map(|r| (r.patient_id.clone().unwrap_or_default(), r.study_instance_uid.clone().unwrap_or_default()))
        .collect();
    ids.sort();
    assert_eq!(ids, vec![("REAL".into(), "1.1".into()), ("TMP1".into(), "1.1".into())]);
}

#[test]
fn invalid_values_are_refused_before_anything_is_written() {
    let bad = [
        PatientValues { patient_birth_date: Some("1970-01-01".into()), ..Default::default() },
        PatientValues { patient_sex: Some("X".into()), ..Default::default() },
        PatientValues { patient_id: Some("  ".into()), ..Default::default() },
        PatientValues { patient_name: Some("A\\B".into()), ..Default::default() },
    ];
    for values in bad {
        assert!(values.validate().is_err(), "{values:?}");
    }
}
