use super::*;
use crate::dimse::scp::mapping::{
    TAG_CONTENT_DATE, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_NUM_SERIES_INSTANCES,
    TAG_PATIENT_AGE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_SERIES_INSTANCE_UID,
    TAG_STUDY_DATE, TAG_STUDY_INSTANCE_UID,
};
use dicom_core::VR;
use dicom_object::InMemDicomObject;
use std::collections::HashSet;
use tempfile::TempDir;

// ── Helpers ───────────────────────────────────────────────────────────────

fn open_temp() -> (ArchiveStore, TempDir) {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    (store, dir)
}

fn no_filters() -> CfindFilters {
    CfindFilters {
        patient_name: None, patient_id: None, patient_birth_date: None,
        patient_sex: None, study_date: None, study_time: None,
        accession_number: None, study_description: None, study_id: None,
        study_instance_uid: None, modality: None, modalities_in_study: None,
        series_description: None, series_instance_uid: None, series_number: None,
        series_date: None, series_time: None,
        sop_class_uid: None, sop_instance_uid: None, instance_number: None,
    }
}

fn minimal_meta(sop_uid: &str, sop_class: &str, study_uid: &str, series_uid: &str) -> InstanceMetadata {
    InstanceMetadata {
        sop_instance_uid:      sop_uid.into(),
        sop_class_uid:         sop_class.into(),
        study_instance_uid:    study_uid.into(),
        series_instance_uid:   series_uid.into(),
        patient_name: None, patient_id: None, issuer_of_patient_id: None,
        patient_birth_date: None, patient_sex: None,
        patient_age: None,
        study_date: None, study_time: None, accession_number: None,
        study_description: None, study_id: None, series_number: None,
        series_description: None, series_date: None, series_time: None,
        modality: None, instance_number: None,
        content_date: None, content_time: None, image_position_patient: None,
        rows: None, cols: None, dose_type: None, dose_summation_type: None,
        dose_grid_scaling: None, structure_set_label: None, structure_set_name: None,
        structure_set_date: None, structure_set_time: None, rt_plan_label: None,
        rt_plan_name: None, rt_plan_date: None, rt_plan_time: None,
        rt_plan_geometry: None, plan_intent: None, treatment_site: None,
    }
}

fn minimal_instance_row(sop_uid: &str, sop_class: &str, study_uid: &str, series_uid: &str) -> InstanceRow {
    InstanceRow {
        sop_instance_uid: sop_uid.into(), sop_class_uid: sop_class.into(),
        study_instance_uid: study_uid.into(), series_instance_uid: series_uid.into(),
        instance_number: None, content_date: None, content_time: None,
        image_position_patient: None, rows: None, cols: None,
        dose_type: None, dose_summation_type: None, dose_grid_scaling: None,
        structure_set_label: None, structure_set_name: None,
        structure_set_date: None, structure_set_time: None,
        rt_plan_label: None, rt_plan_name: None, rt_plan_date: None,
        rt_plan_time: None, rt_plan_geometry: None, plan_intent: None, treatment_site: None,
    }
}

/// Build a minimal encodable dataset carrying the four required UIDs.
fn minimal_dataset(sop_uid: &str, sop_class: &str, study_uid: &str, series_uid: &str) -> InMemDicomObject {
    use crate::dimse::scp::mapping::{TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID};
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_SOP_CLASS_UID, VR::UI, sop_class));
    obj.put(elem_str(TAG_SOP_INSTANCE_UID, VR::UI, sop_uid));
    obj.put(elem_str(TAG_STUDY_INSTANCE_UID, VR::UI, study_uid));
    obj.put(elem_str(TAG_SERIES_INSTANCE_UID, VR::UI, series_uid));
    obj
}

/// Encode `obj` as a bare dataset (no Part-10 meta) and write it to the exact
/// path `store_instance` would use, mimicking a file this gateway wrote earlier.
fn write_bare_file(dir: &std::path::Path, obj: &InMemDicomObject, meta: &InstanceMetadata, explicit: bool) -> std::path::PathBuf {
    use dicom_transfer_syntax_registry::entries::{EXPLICIT_VR_LITTLE_ENDIAN, IMPLICIT_VR_LITTLE_ENDIAN};
    let ts = if explicit { EXPLICIT_VR_LITTLE_ENDIAN.erased() } else { IMPLICIT_VR_LITTLE_ENDIAN.erased() };
    let mut buf = Vec::new();
    obj.write_dataset_with_ts(&mut buf, &ts).unwrap();
    let file_dir = dir.join(sanitize_uid(&meta.study_instance_uid)).join(sanitize_uid(&meta.series_instance_uid));
    std::fs::create_dir_all(&file_dir).unwrap();
    let path = file_dir.join(format!("{}.dcm", sanitize_uid(&meta.sop_instance_uid)));
    std::fs::write(&path, &buf).unwrap();
    path
}

// ── open / ping ───────────────────────────────────────────────────────────

#[test]
fn open_creates_db_file_and_ping_succeeds() {
    let dir = TempDir::new().unwrap();
    let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
    assert!(dir.path().join("archive.db").exists());
    assert!(store.ping().is_ok());
}

// ── store_instance ────────────────────────────────────────────────────────

#[test]
fn store_writes_file_and_db_row() {
    let (store, _dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.1");
    store.store_instance(b"fake", "1.2.840.10008.1.2.1", &meta).unwrap();

    let instances = store.get_instances_for_study("study.1").unwrap();
    assert_eq!(instances.len(), 1);
    assert!(instances[0].file_path.exists());

    let studies = store.find_studies(&no_filters()).unwrap();
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0].study_instance_uid, "study.1");
}

#[test]
fn store_keeps_the_first_copy_of_a_duplicate_sop_uid() {
    let (store, _dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    assert_eq!(store.store_instance(b"v1", "1.2.840.10008.1.2.1", &meta).unwrap(), crate::backend::Stored::New);
    let mut second = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    second.patient_name = Some("OTHER^NAME".into());
    assert_eq!(
        store.store_instance(b"v2", "1.2.840.10008.1.2.1", &second).unwrap(),
        crate::backend::Stored::AlreadyStored,
    );

    let instances = store.get_instance("sop.1").unwrap();
    assert_eq!(instances.len(), 1, "a duplicate must not create a second row");
    let bytes = std::fs::read(&instances[0].file_path).unwrap();
    assert!(bytes.ends_with(b"v1"), "the first file must be kept");
    let studies = store.find_studies(&no_filters()).unwrap();
    assert_eq!(studies[0].patient_name.as_deref(), meta.patient_name.as_deref(), "the first row must be kept");
    let leftovers: Vec<_> = std::fs::read_dir(instances[0].file_path.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no temp file may be left behind");
}

#[test]
fn a_stale_row_without_its_file_does_not_block_a_store() {
    let (store, _dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    store.store_instance(b"v1", "1.2.840.10008.1.2.1", &meta).unwrap();
    let path = store.get_instance("sop.1").unwrap()[0].file_path.clone();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(store.store_instance(b"v2", "1.2.840.10008.1.2.1", &meta).unwrap(), crate::backend::Stored::New);
    assert!(std::fs::read(&path).unwrap().ends_with(b"v2"));
}

#[test]
fn checkpoint_truncates_wal_and_store_stays_usable() {
    let (store, dir) = open_temp();
    for i in 0..3 {
        store.store_instance(
            b"x", "1.2.840.10008.1.2.1",
            &minimal_meta(&format!("sop.{i}"), "1.2.3", "study.1", "series.1"),
        ).unwrap();
    }

    store.checkpoint();

    // A TRUNCATE checkpoint empties the WAL file (it may remain at 0 bytes).
    let wal = dir.path().join("archive.db-wal");
    if wal.exists() {
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0, "WAL should be truncated to 0 bytes");
    }
    // The store is still fully queryable after checkpointing.
    assert_eq!(store.find_studies(&no_filters()).unwrap().len(), 1);
}

// ── find_studies ──────────────────────────────────────────────────────────

#[test]
fn find_studies_no_filter_returns_all() {
    let (store, _dir) = open_temp();
    for i in 1u8..=3 {
        store.store_instance(
            b"x", "1.2.840.10008.1.2.1",
            &minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("series.{i}")),
        ).unwrap();
    }
    assert_eq!(store.find_studies(&no_filters()).unwrap().len(), 3);
}

#[test]
fn find_studies_patient_id_exact_match() {
    let (store, _dir) = open_temp();
    let mut m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    m1.patient_id = Some("P001".into());
    let mut m2 = minimal_meta("sop.2", "1.2.3", "study.2", "series.2");
    m2.patient_id = Some("P002".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

    let rows = store.find_studies(&CfindFilters { patient_id: Some("P001".into()), ..no_filters() }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_instance_uid, "study.1");
}

#[test]
fn find_studies_exact_match_treats_underscore_literally() {
    let (store, _dir) = open_temp();
    let mut m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    m1.patient_id = Some("2016_8_12".into());
    let mut m2 = minimal_meta("sop.2", "1.2.3", "study.2", "series.2");
    m2.patient_id = Some("2016x8x12".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

    let rows = store.find_studies(&CfindFilters { patient_id: Some("2016_8_12".into()), ..no_filters() }).unwrap();
    assert_eq!(rows.len(), 1, "an exact value must match itself and nothing else");
    assert_eq!(rows[0].study_instance_uid, "study.1");
}

#[test]
fn find_studies_modalities_in_study_matches_any_listed_modality() {
    let (store, _dir) = open_temp();
    for (sop, study, series, modality) in [
        ("sop.1", "study.1", "series.1", "CT"),
        ("sop.2", "study.1", "series.2", "RTDOSE"),
        ("sop.3", "study.2", "series.3", "MR"),
    ] {
        let mut m = minimal_meta(sop, "1.2.3", study, series);
        m.modality = Some(modality.into());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    let find = |value: &str| {
        let mut rows = store
            .find_studies(&CfindFilters { modalities_in_study: Some(value.into()), ..no_filters() })
            .unwrap();
        rows.sort_by(|a, b| a.study_instance_uid.cmp(&b.study_instance_uid));
        rows
    };

    let rows = find("RTDOSE");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_instance_uid, "study.1");
    // The filter selects the study; it must not trim what the study reports.
    let mut modalities: Vec<_> = rows[0].modalities_in_study.as_deref().unwrap().split(',').collect();
    modalities.sort();
    assert_eq!(modalities, ["CT", "RTDOSE"]);

    assert_eq!(find(r"MR\RTDOSE").len(), 2, "C-FIND multi-value");
    assert_eq!(find("MR,PT").len(), 1, "QIDO-RS comma list");
    assert_eq!(find("*").len(), 2);
}

#[test]
fn find_studies_patient_name_wildcard() {
    let (store, _dir) = open_temp();
    let mut m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    m1.patient_name = Some("Jones^Alice".into());
    let mut m2 = minimal_meta("sop.2", "1.2.3", "study.2", "series.2");
    m2.patient_name = Some("Smith^Bob".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

    let rows = store.find_studies(&CfindFilters {
        patient_name: Some("*Jones*".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_instance_uid, "study.1");
}

#[test]
fn find_studies_date_range_inclusive() {
    let (store, _dir) = open_temp();
    for (i, date) in ["20240101", "20240601", "20241231"].iter().enumerate() {
        let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
        m.study_date = Some(date.to_string());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    let rows = store.find_studies(&CfindFilters {
        study_date: Some("20240101-20240601".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 2);
}

#[test]
fn find_studies_date_open_end() {
    let (store, _dir) = open_temp();
    for (i, date) in ["20240101", "20241231"].iter().enumerate() {
        let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
        m.study_date = Some(date.to_string());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    // "20240601-" means study_date >= 20240601
    let rows = store.find_studies(&CfindFilters {
        study_date: Some("20240601-".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_date.as_deref(), Some("20241231"));
}

#[test]
fn find_studies_date_open_start() {
    let (store, _dir) = open_temp();
    for (i, date) in ["20240101", "20241231"].iter().enumerate() {
        let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
        m.study_date = Some(date.to_string());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    // "-20240601" means study_date <= 20240601
    let rows = store.find_studies(&CfindFilters {
        study_date: Some("-20240601".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_date.as_deref(), Some("20240101"));
}

#[test]
fn find_studies_time_range_inclusive() {
    let (store, _dir) = open_temp();
    for (i, time) in ["083000", "093000", "103000"].iter().enumerate() {
        let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", &format!("study.{i}"), &format!("s.{i}"));
        m.study_time = Some(time.to_string());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    // "090000-100000" matches 093000 only
    let rows = store.find_studies(&CfindFilters {
        study_time: Some("090000-100000".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_time.as_deref(), Some("093000"));
}

#[test]
fn find_studies_fills_study_description_from_any_instance() {
    let (store, _dir) = open_temp();
    // Instance from the first series lacks a Study Description; stored first to mimic
    // the order in which the bug surfaced.
    let m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.A");
    let mut m2 = minimal_meta("sop.2", "1.2.3", "study.1", "series.B");
    m2.study_description = Some("Chest CT".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

    let rows = store.find_studies(&no_filters()).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].study_description.as_deref(), Some("Chest CT"));
}

// ── find_series ───────────────────────────────────────────────────────────

#[test]
fn find_series_dedups_and_fills_description() {
    let (store, _dir) = open_temp();
    // Two instances in the same series; only the second carries a description.
    let m1 = minimal_meta("sop.1", "1.2.3", "study.1", "series.A");
    let mut m2 = minimal_meta("sop.2", "1.2.3", "study.1", "series.A");
    m2.series_description = Some("Recon".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m1).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m2).unwrap();

    let rows = store.find_series(&CfindFilters {
        series_instance_uid: Some("series.A".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1, "one series must yield exactly one row");
    assert_eq!(rows[0].series_description.as_deref(), Some("Recon"));
}

#[test]
fn find_series_by_study_uid() {
    let (store, _dir) = open_temp();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.1", "series.B")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.3", "1.2.3", "study.2", "series.C")).unwrap();

    let rows = store.find_series(&CfindFilters {
        study_instance_uid: Some("study.1".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 2);
    let uids: HashSet<_> = rows.iter().map(|r| r.series_instance_uid.as_str()).collect();
    assert!(uids.contains("series.A") && uids.contains("series.B"));
}

#[test]
fn find_series_returns_series_date_and_time() {
    let (store, _dir) = open_temp();
    let mut m = minimal_meta("sop.1", "1.2.3", "study.1", "series.A");
    m.series_date = Some("20240315".into());
    m.series_time = Some("143000".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();

    let rows = store.find_series(&CfindFilters {
        series_instance_uid: Some("series.A".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].series_date.as_deref(), Some("20240315"));
    assert_eq!(rows[0].series_time.as_deref(), Some("143000"));
}

#[test]
fn find_series_time_range_matches() {
    let (store, _dir) = open_temp();
    for (i, time) in ["083000", "093000", "103000"].iter().enumerate() {
        let mut m = minimal_meta(&format!("sop.{i}"), "1.2.3", "study.1", &format!("series.{i}"));
        m.series_time = Some(time.to_string());
        store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();
    }
    // "090000-100000" matches 093000 only
    let rows = store.find_series(&CfindFilters {
        series_time: Some("090000-100000".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].series_time.as_deref(), Some("093000"));
}

// ── find_instances ────────────────────────────────────────────────────────

#[test]
fn find_instances_by_series_uid() {
    let (store, _dir) = open_temp();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.1", "series.B")).unwrap();

    let rows = store.find_instances(&CfindFilters {
        series_instance_uid: Some("series.A".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sop_instance_uid, "sop.1");
}

#[test]
fn find_instances_by_sop_class() {
    let (store, _dir) = open_temp();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "CT.CLASS", "study.1", "series.1")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "MR.CLASS", "study.1", "series.1")).unwrap();

    let rows = store.find_instances(&CfindFilters {
        sop_class_uid: Some("CT.CLASS".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].sop_instance_uid, "sop.1");
}

// ── retrieval ─────────────────────────────────────────────────────────────

#[test]
fn get_instances_for_study_returns_existing_file_paths() {
    let (store, _dir) = open_temp();
    store.store_instance(b"d1", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.X", "series.1")).unwrap();
    store.store_instance(b"d2", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.X", "series.2")).unwrap();

    let instances = store.get_instances_for_study("study.X").unwrap();
    assert_eq!(instances.len(), 2);
    for inst in &instances {
        assert!(inst.file_path.exists(), "file missing: {:?}", inst.file_path);
    }
}

#[test]
fn get_instances_for_series() {
    let (store, _dir) = open_temp();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.X", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.X", "series.B")).unwrap();

    let instances = store.get_instances_for_series("series.A").unwrap();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].sop_instance_uid, "sop.1");
}

#[test]
fn get_instance_by_sop_uid() {
    let (store, _dir) = open_temp();
    store.store_instance(b"abc", "1.2.840.10008.1.2.1", &minimal_meta("sop.42", "1.2.3", "study.1", "series.1")).unwrap();

    let instances = store.get_instance("sop.42").unwrap();
    assert_eq!(instances.len(), 1);
    assert_eq!(instances[0].sop_class_uid, "1.2.3");
    assert_eq!(instances[0].transfer_syntax, "1.2.840.10008.1.2.1");
}

#[test]
fn get_instance_unknown_uid_returns_empty() {
    let (store, _dir) = open_temp();
    assert!(store.get_instance("no-such-uid").unwrap().is_empty());
}

// ── delete_scope ──────────────────────────────────────────────────────────

#[test]
fn delete_instance_scope_removes_file_row_and_empty_dirs() {
    let (store, dir) = open_temp();
    store.store_instance(b"d", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.1")).unwrap();
    let path = store.get_instance("sop.1").unwrap()[0].file_path.clone();

    let scope = DeleteScope::Instance { study_uid: "study.1", series_uid: "series.1", sop_uid: "sop.1" };
    assert_eq!(store.delete_scope(&scope).unwrap(), 1);

    assert!(!path.exists());
    assert!(store.get_instance("sop.1").unwrap().is_empty());
    // Series and study directories are pruned, the archive root survives.
    assert!(!path.parent().unwrap().exists());
    assert!(!path.parent().unwrap().parent().unwrap().exists());
    assert!(dir.path().exists());
}

#[test]
fn delete_series_scope_removes_only_that_series() {
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"b", "1.2.3", &minimal_meta("sop.2", "1.2.3", "study.1", "series.B")).unwrap();

    let scope = DeleteScope::Series { study_uid: "study.1", series_uid: "series.A" };
    assert_eq!(store.delete_scope(&scope).unwrap(), 1);

    assert!(store.get_instances_for_series("series.A").unwrap().is_empty());
    let survivor = store.get_instances_for_series("series.B").unwrap();
    assert_eq!(survivor.len(), 1);
    assert!(survivor[0].file_path.exists());
    // The study directory still holds series.B.
    assert!(survivor[0].file_path.parent().unwrap().parent().unwrap().exists());
}

#[test]
fn delete_study_scope_removes_all_instances() {
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"b", "1.2.3", &minimal_meta("sop.2", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"c", "1.2.3", &minimal_meta("sop.3", "1.2.3", "study.1", "series.B")).unwrap();

    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "study.1" }).unwrap(), 3);
    assert!(store.find_studies(&no_filters()).unwrap().is_empty());
}

#[test]
fn delete_unknown_uid_returns_zero() {
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.1")).unwrap();
    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "no.such" }).unwrap(), 0);
    assert_eq!(store.get_instance("sop.1").unwrap().len(), 1);
}

#[test]
fn delete_wrong_parent_uid_matches_nothing() {
    // Every UID from the request path must match — a wrong study UID must not
    // delete an existing series/instance (unlike retrieve's leaf-UID match).
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.1")).unwrap();

    let series = DeleteScope::Series { study_uid: "study.WRONG", series_uid: "series.1" };
    assert_eq!(store.delete_scope(&series).unwrap(), 0);
    let instance = DeleteScope::Instance {
        study_uid: "study.1", series_uid: "series.WRONG", sop_uid: "sop.1",
    };
    assert_eq!(store.delete_scope(&instance).unwrap(), 0);
    assert_eq!(store.get_instance("sop.1").unwrap().len(), 1);
}

#[test]
fn delete_with_missing_file_still_prunes_row() {
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.1")).unwrap();
    let path = store.get_instance("sop.1").unwrap()[0].file_path.clone();
    std::fs::remove_file(&path).unwrap();

    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "study.1" }).unwrap(), 1);
    assert!(store.get_instance("sop.1").unwrap().is_empty());
}

#[test]
fn reconcile_after_delete_finds_nothing() {
    // Files and rows go together, so the startup reconcile must neither
    // resurrect a deleted instance (orphan file) nor prune anything (stale row).
    let (store, _dir) = open_temp();
    store.store_instance(b"a", "1.2.3", &minimal_meta("sop.1", "1.2.3", "study.1", "series.1")).unwrap();
    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "study.1" }).unwrap(), 1);

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!((stats.added, stats.pruned, stats.errors), (0, 0, 0));
    assert!(store.find_studies(&no_filters()).unwrap().is_empty());
}

// ── cfind_to_archive_filters ──────────────────────────────────────────────

#[test]
fn cfind_filters_extracted_from_dicom_object() {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_PATIENT_ID, VR::LO, "P001"));
    obj.put(elem_str(TAG_STUDY_DATE, VR::DA, "20240101"));
    obj.put(elem_str(TAG_STUDY_INSTANCE_UID, VR::UI, "study.uid.1"));
    let f = cfind_to_archive_filters(&obj);
    assert_eq!(f.patient_id, Some("P001".into()));
    assert_eq!(f.study_date, Some("20240101".into()));
    assert_eq!(f.study_instance_uid, Some("study.uid.1".into()));
}

#[test]
fn cfind_filters_empty_string_becomes_none() {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_PATIENT_NAME, VR::PN, ""));
    assert_eq!(cfind_to_archive_filters(&obj).patient_name, None);
}

#[test]
fn cfind_filters_wildcard_star_becomes_none() {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_PATIENT_NAME, VR::PN, "*"));
    assert_eq!(cfind_to_archive_filters(&obj).patient_name, None);
}

// ── dataset builders ──────────────────────────────────────────────────────

#[test]
fn instance_row_to_cfind_dataset_sparse_response() {
    let mut row = minimal_instance_row("sop.1", "1.2.3", "study.1", "series.1");
    row.instance_number = Some("5".into());
    row.content_date    = Some("20240101".into());

    // request only instance_number — content_date must be absent
    let req: HashSet<_> = HashSet::from([TAG_INSTANCE_NUMBER]);
    let obj = instance_row_to_cfind_dataset(&row, &req).unwrap();
    assert!(obj.element(TAG_INSTANCE_NUMBER).is_ok());
    assert!(obj.element(TAG_CONTENT_DATE).is_err());
}

#[test]
fn study_row_to_cfind_dataset_includes_modalities() {
    let row = StudyRow {
        study_instance_uid: "study.1".into(),
        modalities_in_study: Some("CT,MR".into()),
        patient_name: None, patient_id: None, patient_birth_date: None,
        patient_sex: None, patient_age: None, study_date: None, study_time: None,
        accession_number: None, study_description: None, study_id: None,
    };
    let req: HashSet<_> = HashSet::from([TAG_MODALITIES_IN_STUDY]);
    let obj = study_row_to_cfind_dataset(&row, &req).unwrap();
    let val = obj.element(TAG_MODALITIES_IN_STUDY).unwrap()
        .value().to_str().expect("modalities should be a string value");
    assert!(val.contains("CT"), "CT missing in {val:?}");
    assert!(val.contains("MR"), "MR missing in {val:?}");
}

#[test]
fn series_row_to_cfind_dataset_includes_study_uid() {
    let row = SeriesRow {
        series_instance_uid: "series.1".into(),
        study_instance_uid:  "study.1".into(),
        modality: Some("CT".into()),
        series_description: None, series_number: None,
        series_date: None, series_time: None,
        number_of_series_related_instances: 0,
    };
    let obj = series_row_to_cfind_dataset(&row, &HashSet::new()).unwrap();
    // study_instance_uid is always included
    let val = obj.element(TAG_STUDY_INSTANCE_UID).unwrap()
        .value().to_str().unwrap();
    assert_eq!(val.as_ref(), "study.1");
    // series_instance_uid same
    let val2 = obj.element(TAG_SERIES_INSTANCE_UID).unwrap()
        .value().to_str().unwrap();
    assert_eq!(val2.as_ref(), "series.1");
}

#[test]
fn study_row_to_cfind_dataset_computes_patient_age() {
    // No stored PatientAge → derive from birth date and study date.
    let row = StudyRow {
        study_instance_uid: "study.1".into(),
        patient_birth_date: Some("19800115".into()),
        study_date: Some("20240315".into()),
        patient_age: None,
        modalities_in_study: None,
        patient_name: None, patient_id: None, patient_sex: None,
        study_time: None, accession_number: None, study_description: None, study_id: None,
    };
    let req: HashSet<_> = HashSet::from([TAG_PATIENT_AGE]);
    let obj = study_row_to_cfind_dataset(&row, &req).unwrap();
    let val = obj.element(TAG_PATIENT_AGE).unwrap().value().to_str().unwrap();
    assert_eq!(val.trim().trim_end_matches('\0'), "044Y");
}

#[test]
fn study_row_to_cfind_dataset_prefers_stored_patient_age() {
    // A stored PatientAge wins over any derivable value.
    let row = StudyRow {
        study_instance_uid: "study.1".into(),
        patient_birth_date: Some("19800115".into()),
        study_date: Some("20240315".into()),
        patient_age: Some("040Y".into()),
        modalities_in_study: None,
        patient_name: None, patient_id: None, patient_sex: None,
        study_time: None, accession_number: None, study_description: None, study_id: None,
    };
    let req: HashSet<_> = HashSet::from([TAG_PATIENT_AGE]);
    let obj = study_row_to_cfind_dataset(&row, &req).unwrap();
    let val = obj.element(TAG_PATIENT_AGE).unwrap().value().to_str().unwrap();
    assert_eq!(val.trim().trim_end_matches('\0'), "040Y");
}

#[test]
fn compute_patient_age_handles_birthday_boundary() {
    // Birthday already passed in the reference year.
    assert_eq!(compute_patient_age(Some("19800115"), Some("20240315")).as_deref(), Some("044Y"));
    // Birthday not yet reached → one year less.
    assert_eq!(compute_patient_age(Some("19800615"), Some("20240315")).as_deref(), Some("043Y"));
    // Missing or malformed inputs yield nothing.
    assert_eq!(compute_patient_age(None, Some("20240315")), None);
    assert_eq!(compute_patient_age(Some("1980"), Some("20240315")), None);
}

#[test]
fn find_series_reports_number_of_related_instances() {
    let (store, _dir) = open_temp();
    // Series A has two instances, series B has one.
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.1", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.2", "1.2.3", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &minimal_meta("sop.3", "1.2.3", "study.1", "series.B")).unwrap();

    let rows = store.find_series(&CfindFilters {
        series_instance_uid: Some("series.A".into()), ..no_filters()
    }).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].number_of_series_related_instances, 2);

    // And it surfaces in the response dataset as (0020,1209).
    let req: HashSet<_> = HashSet::from([TAG_NUM_SERIES_INSTANCES]);
    let obj = series_row_to_cfind_dataset(&rows[0], &req).unwrap();
    let val = obj.element(TAG_NUM_SERIES_INSTANCES).unwrap().value().to_str().unwrap();
    assert_eq!(val.trim().trim_end_matches('\0'), "2");
}

#[test]
fn cfind_response_round_trips_non_ascii_patient_name() {
    use crate::dimse::scp::mapping::TAG_SPECIFIC_CHAR_SET;
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    let (store, _dir) = open_temp();
    let mut m = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    m.patient_name = Some("Müller^Håkon=山田".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();

    // Stored and read back as UTF-8.
    let rows = store.find_studies(&no_filters()).unwrap();
    assert_eq!(rows[0].patient_name.as_deref(), Some("Müller^Håkon=山田"));

    // The response dataset declares UTF-8 because it carries non-ASCII text.
    let req: HashSet<_> = HashSet::from([TAG_PATIENT_NAME]);
    let obj = study_row_to_cfind_dataset(&rows[0], &req).unwrap();
    let cs = obj.element(TAG_SPECIFIC_CHAR_SET).unwrap().value().to_str().unwrap();
    assert_eq!(cs.trim().trim_end_matches('\0'), "ISO_IR 192");

    // Encode → decode (Implicit VR LE) preserves the name via the declared charset.
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut buf = Vec::new();
    obj.write_dataset_with_ts(&mut buf, &ts).unwrap();
    let decoded = InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(&buf), &ts).unwrap();
    let name = decoded.element(TAG_PATIENT_NAME).unwrap().value().to_str().unwrap();
    assert_eq!(name.trim_end(), "Müller^Håkon=山田");
}

#[test]
fn extract_metadata_decodes_non_ascii_name_via_charset() {
    use crate::dimse::scp::mapping::{
        TAG_SERIES_INSTANCE_UID as SER, TAG_SOP_CLASS_UID as SC, TAG_SOP_INSTANCE_UID as SI,
        TAG_SPECIFIC_CHAR_SET, TAG_STUDY_INSTANCE_UID as STU,
    };
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    // A wire dataset that declares UTF-8 and carries a non-ASCII PatientName.
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_SPECIFIC_CHAR_SET, VR::CS, "ISO_IR 192"));
    obj.put(elem_str(SC, VR::UI, "1.2.3"));
    obj.put(elem_str(SI, VR::UI, "1.2.3.4"));
    obj.put(elem_str(STU, VR::UI, "1.2.3.5"));
    obj.put(elem_str(SER, VR::UI, "1.2.3.6"));
    obj.put(elem_str(TAG_PATIENT_NAME, VR::PN, "Müller^Hans"));

    // Serialize and re-read so the decoder actually applies the declared charset.
    let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut buf = Vec::new();
    obj.write_dataset_with_ts(&mut buf, &ts).unwrap();
    let decoded = InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(&buf), &ts).unwrap();

    let meta = extract_instance_metadata(&decoded).unwrap();
    assert_eq!(meta.patient_name.as_deref(), Some("Müller^Hans"));
}

#[test]
fn cfind_response_ascii_only_omits_charset() {
    use crate::dimse::scp::mapping::TAG_SPECIFIC_CHAR_SET;

    let (store, _dir) = open_temp();
    let mut m = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    m.patient_name = Some("SMITH^JOHN".into());
    store.store_instance(b"x", "1.2.840.10008.1.2.1", &m).unwrap();

    let rows = store.find_studies(&no_filters()).unwrap();
    let req: HashSet<_> = HashSet::from([TAG_PATIENT_NAME]);
    let obj = study_row_to_cfind_dataset(&rows[0], &req).unwrap();
    // Pure ASCII → left in the default repertoire, no SpecificCharacterSet.
    assert!(obj.element(TAG_SPECIFIC_CHAR_SET).is_err());
}

// ── dicom_to_sql_like ─────────────────────────────────────────────────────

#[test]
fn sql_like_star_becomes_percent() {
    let (p, is_like) = dicom_to_sql_like("*Jones*");
    assert_eq!(p, "%Jones%");
    assert!(is_like);
}

#[test]
fn sql_like_question_becomes_underscore() {
    let (p, is_like) = dicom_to_sql_like("J?nes");
    assert_eq!(p, "J_nes");
    assert!(is_like);
}

#[test]
fn sql_like_no_wildcard_is_exact() {
    let (p, is_like) = dicom_to_sql_like("Jones");
    assert_eq!(p, "Jones");
    assert!(!is_like);
}

#[test]
fn sql_like_percent_is_escaped() {
    let (p, is_like) = dicom_to_sql_like("50%*");
    assert_eq!(p, r"50\%%");
    assert!(is_like);
}

#[test]
fn sql_like_exact_value_keeps_underscore_and_percent() {
    let (p, is_like) = dicom_to_sql_like("2016_8%");
    assert_eq!(p, "2016_8%");
    assert!(!is_like);
}

// ── sanitize_uid ──────────────────────────────────────────────────────────

#[test]
fn sanitize_uid_keeps_alphanumeric_and_dots() {
    assert_eq!(sanitize_uid("1.2.3.4"), "1.2.3.4");
}

#[test]
fn sanitize_uid_removes_special_chars() {
    assert_eq!(sanitize_uid("1.2/3\\4 5"), "1.2345");
}

// ── list_sop_classes ──────────────────────────────────────────────────────

#[test]
fn list_sop_classes_distinct_and_counted_per_scope() {
    let (store, _dir) = open_temp();
    // Two SOP classes in study.1: CT in series.A, RTDOSE in series.B.
    store.store_instance(b"x", "1.2.840.10008.1.2.1",
        &minimal_meta("sop.ct.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1",
        &minimal_meta("sop.ct.2", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.A")).unwrap();
    store.store_instance(b"x", "1.2.840.10008.1.2.1",
        &minimal_meta("sop.dose", "1.2.840.10008.5.1.4.1.1.481.2", "study.1", "series.B")).unwrap();

    let mut study_classes = store.list_sop_classes(ScopeColumn::Study, "study.1").unwrap();
    study_classes.sort();
    assert_eq!(study_classes, vec![
        ("1.2.840.10008.5.1.4.1.1.2".to_string(), 2),
        ("1.2.840.10008.5.1.4.1.1.481.2".to_string(), 1),
    ]);

    let series_classes = store.list_sop_classes(ScopeColumn::Series, "series.A").unwrap();
    assert_eq!(series_classes, vec![("1.2.840.10008.5.1.4.1.1.2".to_string(), 2)]);

    let instance_classes = store.list_sop_classes(ScopeColumn::Instance, "sop.dose").unwrap();
    assert_eq!(instance_classes, vec![("1.2.840.10008.5.1.4.1.1.481.2".to_string(), 1)]);

    assert!(store.list_sop_classes(ScopeColumn::Study, "no.such.study").unwrap().is_empty());
}

// ── reconcile_with_filesystem ─────────────────────────────────────────────

#[test]
fn store_instance_writes_part10_and_reads_back_bare() {
    // store_instance must persist a self-describing Part-10 file, and
    // read_instance_bytes must return exactly the original dataset payload.
    let (store, _dir) = open_temp();
    let obj = minimal_dataset("sop.1", "1.2.3", "study.1", "series.1");
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
    let mut dataset = Vec::new();
    obj.write_dataset_with_ts(&mut dataset, &EXPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    store.store_instance(&dataset, "1.2.840.10008.1.2.1", &meta).unwrap();

    let path = store.get_instance("sop.1").unwrap()[0].file_path.clone();
    let on_disk = std::fs::read(&path).unwrap();
    // Standard Part-10: 128-byte preamble then the DICM magic.
    assert_eq!(&on_disk[128..132], b"DICM");
    assert!(on_disk.len() > 132 + dataset.len(), "meta group must be present");
    // Round-trip: the retrieval path recovers the exact dataset bytes.
    assert_eq!(read_instance_bytes(&path).unwrap(), dataset);
}

#[test]
fn open_instance_payload_leaves_large_files_on_disk_and_reads_small_ones() {
    use crate::backend::Payload;
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;

    let (store, _dir) = open_temp();
    let small_obj = minimal_dataset("sop.small", "1.2.3", "study.1", "series.1");
    let mut small = Vec::new();
    small_obj.write_dataset_with_ts(&mut small, &EXPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    store.store_instance(&small, "1.2.840.10008.1.2.1", &minimal_meta("sop.small", "1.2.3", "study.1", "series.1")).unwrap();
    let large: Vec<u8> = (0..(5 << 20)).map(|i| (i % 251) as u8).collect();
    store.store_instance(&large, "1.2.840.10008.1.2", &minimal_meta("sop.large", "1.2.3", "study.1", "series.1")).unwrap();

    let small_path = store.get_instance("sop.small").unwrap()[0].file_path.clone();
    let payload = open_instance_payload(&small_path).unwrap();
    assert!(matches!(payload, Payload::Memory(_)), "a small file is read whole");
    assert_eq!(payload.bytes().unwrap(), small);

    let large_path = store.get_instance("sop.large").unwrap()[0].file_path.clone();
    let payload = open_instance_payload(&large_path).unwrap();
    assert!(matches!(payload, Payload::File(_)), "a large file stays on disk");
    assert_eq!(payload.len(), large.len() as u64, "only the dataset, not the Part-10 header");
    assert_eq!(payload.bytes().unwrap(), large);
}

#[test]
fn open_instance_payload_streams_a_large_legacy_bare_file_from_its_start() {
    use crate::backend::Payload;
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("bare.dcm");
    let data = vec![7u8; STREAM_FROM_FILE_MIN as usize + 10];
    std::fs::write(&path, &data).unwrap();
    let payload = open_instance_payload(&path).unwrap();
    assert!(matches!(payload, Payload::File(_)));
    assert_eq!(payload.len(), data.len() as u64);
}

#[test]
fn reconcile_reads_transfer_syntax_from_part10_meta() {
    // A Part-10 file written by store_instance, then the DB is wiped: reconcile
    // must re-index it, reading the TS from the File Meta group (no inference).
    let (store, _dir) = open_temp();
    let obj = minimal_dataset("sop.p", "1.2.3", "study.p", "series.p");
    let meta = minimal_meta("sop.p", "1.2.3", "study.p", "series.p");
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;
    let mut dataset = Vec::new();
    obj.write_dataset_with_ts(&mut dataset, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    store.store_instance(&dataset, "1.2.840.10008.1.2", &meta).unwrap();
    // Wipe the index, leaving only the Part-10 file on disk.
    store.delete_instance("sop.p").unwrap();
    assert!(store.get_instance("sop.p").unwrap().is_empty());

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!((stats.added, stats.pruned, stats.errors), (1, 0, 0));
    let stored = store.get_instance("sop.p").unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].transfer_syntax, "1.2.840.10008.1.2");
}

#[test]
fn reconcile_indexes_legacy_bare_files_into_empty_db() {
    // Files on disk in the pre-Part-10 bare-dataset format, DB knows nothing.
    let (store, dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.1");
    let obj = minimal_dataset("sop.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.1");
    write_bare_file(dir.path(), &obj, &meta, /* explicit */ true);

    assert!(store.find_studies(&no_filters()).unwrap().is_empty());
    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!((stats.added, stats.pruned, stats.errors), (1, 0, 0));

    let studies = store.find_studies(&no_filters()).unwrap();
    assert_eq!(studies.len(), 1);
    assert_eq!(studies[0].study_instance_uid, "study.1");
    // Transfer syntax inferred as Explicit VR LE and recorded for retrieval.
    let stored = store.get_instance("sop.1").unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].transfer_syntax, "1.2.840.10008.1.2.1");
}

#[test]
fn reconcile_infers_implicit_vr_le() {
    let (store, dir) = open_temp();
    let meta = minimal_meta("sop.i", "1.2.3", "study.i", "series.i");
    let obj = minimal_dataset("sop.i", "1.2.3", "study.i", "series.i");
    write_bare_file(dir.path(), &obj, &meta, /* explicit */ false);

    assert_eq!(store.reconcile_with_filesystem().unwrap().added, 1);
    let stored = store.get_instance("sop.i").unwrap();
    assert_eq!(stored[0].transfer_syntax, "1.2.840.10008.1.2");
}

#[test]
fn reconcile_prunes_rows_whose_files_are_gone() {
    let (store, _dir) = open_temp();
    store.store_instance(b"real-bytes-ignored", "1.2.840.10008.1.2.1",
        &minimal_meta("sop.gone", "1.2.3", "study.1", "series.1")).unwrap();
    // Delete the file behind the row, leaving the DB stale.
    let path = store.get_instance("sop.gone").unwrap()[0].file_path.clone();
    std::fs::remove_file(&path).unwrap();

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!((stats.added, stats.pruned, stats.errors), (0, 1, 0));
    assert!(store.get_instance("sop.gone").unwrap().is_empty());
}

#[test]
fn reconcile_is_noop_when_index_matches_disk() {
    // A file stored normally: file on disk AND row in DB. Reconcile must not
    // touch it (path already indexed → skipped without decoding the bytes).
    let (store, _dir) = open_temp();
    let obj = minimal_dataset("sop.1", "1.2.3", "study.1", "series.1");
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    // Encode real bytes so store_instance writes a decodable file.
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
    let mut buf = Vec::new();
    obj.write_dataset_with_ts(&mut buf, &EXPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    store.store_instance(&buf, "1.2.840.10008.1.2.1", &meta).unwrap();

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!((stats.added, stats.pruned, stats.errors), (0, 0, 0));
    assert_eq!(store.find_studies(&no_filters()).unwrap().len(), 1);
}

/// Pins the sparse reconcile read: a Part-10 file truncated inside its
/// PixelData (which a full parse rejects) must still be indexed — the
/// indexer only reads the header region.
#[test]
fn reconcile_indexes_part10_file_with_truncated_pixel_data() {
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;

    let (store, dir) = open_temp();

    let mut obj = minimal_dataset("sop.trunc", "1.2.3", "study.t", "series.t");
    obj.put(dicom_core::DataElement::new(
        dicom_core::Tag(0x7FE0, 0x0010),
        VR::OB,
        dicom_core::PrimitiveValue::from(vec![0u8; 1_000_000]),
    ));
    let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut dataset = Vec::new();
    obj.write_dataset_with_ts(&mut dataset, &ts).unwrap();

    let mut part10 = crate::dicomweb::part10::part10_header(
        "1.2.3",
        "sop.trunc",
        EXPLICIT_VR_LITTLE_ENDIAN.uid(),
    )
    .unwrap();
    part10.extend_from_slice(&dataset);
    let file_dir = dir.path().join("study.t").join("series.t");
    std::fs::create_dir_all(&file_dir).unwrap();
    std::fs::write(
        file_dir.join("sop.trunc.dcm"),
        &part10[..part10.len() - 500_000], // cut inside PixelData
    )
    .unwrap();

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!(stats.added, 1, "truncated PixelData must not block indexing");
    assert_eq!(stats.errors, 0);
    let rows = store.get_instance("sop.trunc").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].transfer_syntax, EXPLICIT_VR_LITTLE_ENDIAN.uid());
}

#[test]
fn reconcile_counts_undecodable_file_as_error() {
    let (store, dir) = open_temp();
    // A good file plus a junk .dcm that cannot be decoded.
    let meta = minimal_meta("sop.ok", "1.2.3", "study.1", "series.1");
    let obj = minimal_dataset("sop.ok", "1.2.3", "study.1", "series.1");
    write_bare_file(dir.path(), &obj, &meta, true);
    let junk_dir = dir.path().join("study.1").join("series.1");
    std::fs::write(junk_dir.join("garbage.dcm"), b"not a dicom dataset at all").unwrap();

    let stats = store.reconcile_with_filesystem().unwrap();
    assert_eq!(stats.added, 1);
    assert_eq!(stats.errors, 1);
    assert!(store.get_instance("sop.ok").unwrap().len() == 1);
}

/// Ignored micro-benchmark for plan-10's verification: rebuild the index over
/// 200 x 1 MiB Part-10 files and print the wall clock (run with
/// `cargo test --release bench_reconcile_200_files -- --ignored --nocapture`).
/// Measured ~99 ms (~0.5 ms/file) after the sparse-read switch — parallel
/// reconcile indexing (plan-10 change 6) stays deferred.
#[test]
#[ignore]
fn bench_reconcile_200_files() {
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;
    let (store, dir) = open_temp();
    let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
    for i in 0..200 {
        let mut obj = minimal_dataset(&format!("sop.{i}"), "1.2.3", "study.b", "series.b");
        obj.put(dicom_core::DataElement::new(
            dicom_core::Tag(0x7FE0, 0x0010), VR::OB,
            dicom_core::PrimitiveValue::from(vec![0u8; 1_048_576])));
        let mut dataset = Vec::new();
        obj.write_dataset_with_ts(&mut dataset, &ts).unwrap();
        let meta = minimal_meta(&format!("sop.{i}"), "1.2.3", "study.b", "series.b");
        store.store_instance(&dataset, EXPLICIT_VR_LITTLE_ENDIAN.uid(), &meta).unwrap();
    }
    // wipe the index, keep the files
    {
        let (store2, _) = (ArchiveStore::open(dir.path().to_path_buf()).unwrap(), ());
        for i in 0..200 { store2.delete_instance(&format!("sop.{i}")).unwrap(); }
        let start = std::time::Instant::now();
        let stats = store2.reconcile_with_filesystem().unwrap();
        eprintln!("BENCH reconcile: added={} in {:?}", stats.added, start.elapsed());
        assert_eq!(stats.added, 200);
    }
}

// ── Change log (plan 16) ──────────────────────────────────────────────────

/// Append `n` `NewInstance` entries for `patient`, returning their seqs.
fn record_arrivals(store: &ArchiveStore, patient: Option<&str>, n: usize) {
    let entries: Vec<NewChange> = (0..n)
        .map(|i| NewChange {
            change_type: CHANGE_NEW_INSTANCE,
            patient_id: patient.map(str::to_string),
            study_instance_uid: Some("study.1".into()),
            series_instance_uid: Some("series.1".into()),
            sop_instance_uid: Some(format!("sop.{i}")),
        })
        .collect();
    store.record_changes(&entries).unwrap();
}

fn all_seqs(store: &ArchiveStore) -> Vec<i64> {
    let head = store.changes_head().unwrap();
    store.query_changes(0, head, None, 10_000).unwrap().iter().map(|r| r.seq).collect()
}

#[test]
fn change_seq_never_reused_after_pruning() {
    // The AUTOINCREMENT regression test: without the keyword SQLite reuses
    // rowids freed by the prune, and the post-prune inserts would land back
    // inside a range clients have already consumed.
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 200);
    let pruned_max = *all_seqs(&store).last().unwrap();

    store.prune_changes(50).unwrap();
    assert_eq!(all_seqs(&store).len(), 50);

    record_arrivals(&store, Some("P1"), 10);
    let seqs = all_seqs(&store);
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq must increase strictly: {seqs:?}");
    assert!(
        seqs.iter().rev().take(10).all(|&s| s > pruned_max),
        "post-prune seqs must exceed every pruned one"
    );
}

#[test]
fn change_cursor_pages_cover_every_entry_exactly_once() {
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 40);

    let mut seen: Vec<i64> = Vec::new();
    let mut cursor = 0i64;
    loop {
        let head = store.changes_head().unwrap();
        let mut page = store.query_changes(cursor, head, None, 8).unwrap();
        let done = page.len() <= 7;
        page.truncate(7);
        if page.is_empty() {
            break;
        }
        cursor = page.last().unwrap().seq;
        seen.extend(page.iter().map(|r| r.seq));
        if done {
            break;
        }
    }

    assert_eq!(seen, all_seqs(&store), "paging must yield every entry, in order, once");
}

#[test]
fn changes_oldest_tracks_the_prune() {
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 100);
    store.prune_changes(10).unwrap();

    let oldest = store.changes_oldest_cached();
    assert_eq!(oldest, store.changes_oldest().unwrap().unwrap());
    assert_eq!(oldest, 91, "the newest 10 of 100 entries survive");
    assert_eq!(store.changes_head().unwrap(), 100);
    assert_eq!(all_seqs(&store).len(), 10);
}

#[test]
fn empty_change_log_reports_a_head_above_every_issued_seq() {
    // A log emptied outright (not by the count-based prune, which always keeps
    // the newest entry) must not restart numbering at 0 — a client holding an
    // old cursor would then never see anything again.
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 5);
    store.db.get().unwrap().execute_batch("DELETE FROM changes").unwrap();

    assert_eq!(store.changes_head().unwrap(), 5);
    store.refresh_changes_oldest();
    assert_eq!(store.changes_oldest_cached(), 6, "nothing retained: oldest is head + 1");
}

#[test]
fn change_patient_filter_returns_only_that_patient() {
    let (store, _dir) = open_temp();
    for _ in 0..5 {
        record_arrivals(&store, Some("P1"), 1);
        record_arrivals(&store, Some("P2"), 1);
    }
    let head = store.changes_head().unwrap();
    let rows = store.query_changes(0, head, Some("P1"), 100).unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|r| r.patient_id.as_deref() == Some("P1")));
    // The head is global, so a filtered client's cursor still skips past the
    // other patient's entries instead of re-reading them on every poll.
    assert_eq!(head, 10);
}

#[test]
fn change_level_patient_collapses_a_burst() {
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 250);
    record_arrivals(&store, Some("P2"), 250);

    let head = store.changes_head().unwrap();
    let mut patients = store.query_changed_patients(0, head, None, 1000).unwrap();
    patients.sort();
    assert_eq!(patients, vec!["P1".to_string(), "P2".to_string()]);
}

#[test]
fn change_without_patient_collapses_to_the_empty_string() {
    // An instance stored without a PatientID must stay visible rather than be
    // silently dropped from the grouped result.
    let (store, _dir) = open_temp();
    record_arrivals(&store, None, 3);
    let head = store.changes_head().unwrap();
    assert_eq!(store.query_changed_patients(0, head, None, 100).unwrap(), vec![String::new()]);
}

#[test]
fn lagged_marker_is_visible_in_the_range_it_covers() {
    let (store, _dir) = open_temp();
    record_arrivals(&store, Some("P1"), 2);
    store
        .record_changes(&[NewChange { change_type: CHANGE_LAGGED, ..Default::default() }])
        .unwrap();
    let head = store.changes_head().unwrap();

    assert!(store.changes_lagged_in_range(0, head).unwrap());
    // A client whose cursor is already past the gap has lost nothing.
    assert!(!store.changes_lagged_in_range(head, head).unwrap());
}

#[test]
fn delete_scope_records_one_change_per_scope() {
    let (store, _dir) = open_temp();
    store.set_changes_enabled(true);
    let mut meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    meta.patient_id = Some("P4711".into());
    store.store_instance(&[0u8; 4], "1.2.840.10008.1.2", &meta).unwrap();

    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "study.1" }).unwrap(), 1);

    let head = store.changes_head().unwrap();
    let rows = store.query_changes(0, head, None, 10).unwrap();
    assert_eq!(rows.len(), 1, "one entry per delete scope");
    assert_eq!(rows[0].change_type, CHANGE_DELETED);
    assert_eq!(rows[0].patient_id.as_deref(), Some("P4711"));
    assert_eq!(rows[0].study_instance_uid.as_deref(), Some("study.1"));
    assert_eq!(rows[0].series_instance_uid, None, "a study scope names no series");
    assert_eq!(rows[0].sop_instance_uid, None);
}

#[test]
fn delete_scope_records_nothing_when_the_feed_is_disabled() {
    let (store, _dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    store.store_instance(&[0u8; 4], "1.2.840.10008.1.2", &meta).unwrap();

    assert_eq!(store.delete_scope(&DeleteScope::Study { study_uid: "study.1" }).unwrap(), 1);
    assert_eq!(store.changes_head().unwrap(), 0);
}

#[test]
fn a_rolled_back_delete_leaves_no_change_entry() {
    // The `Deleted` entry shares the transaction that removes the rows, so the
    // log can never claim a deletion that did not commit.
    let (store, _dir) = open_temp();
    store.set_changes_enabled(true);
    let meta = minimal_meta("sop.1", "1.2.3", "study.1", "series.1");
    store.store_instance(&[0u8; 4], "1.2.840.10008.1.2", &meta).unwrap();

    {
        let conn = store.db.get().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute("DELETE FROM instances WHERE sop_instance_uid = ?1", ["sop.1"]).unwrap();
        ArchiveStore::record_change_on(
            &tx,
            &NewChange::deleted(None, Some("study.1".into()), None, None),
        )
        .unwrap();
        // Dropped without commit — rolls back.
    }

    assert_eq!(store.get_instance("sop.1").unwrap().len(), 1, "the row must come back");
    assert!(all_seqs(&store).is_empty(), "no change entry may survive the rollback");
}

// ── file_sizes ────────────────────────────────────────────────────────────

fn on_disk(store: &ArchiveStore, sop: &str) -> u64 {
    std::fs::metadata(&store.get_instance(sop).unwrap()[0].file_path).unwrap().len()
}

#[test]
fn file_sizes_sum_the_files_of_each_scope() {
    let (store, _dir) = open_temp();
    for (sop, series, len) in [("sop.1", "series.1", 100), ("sop.2", "series.1", 300), ("sop.3", "series.2", 50)] {
        let meta = minimal_meta(sop, "1.2.840.10008.5.1.4.1.1.2", "study.1", series);
        store.store_instance(&vec![0u8; len], "1.2.840.10008.1.2.1", &meta).unwrap();
    }
    let (s1, s2, s3) = (on_disk(&store, "sop.1"), on_disk(&store, "sop.2"), on_disk(&store, "sop.3"));
    assert_eq!(s2 - s1, 200, "each file is its header plus the dataset bytes");

    let uids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let studies = store.file_sizes(ScopeColumn::Study, &uids(&["study.1", "study.gone"])).unwrap();
    assert_eq!(studies.get("study.1"), Some(&(s1 + s2 + s3)));
    assert_eq!(studies.get("study.gone"), None);
    let series = store.file_sizes(ScopeColumn::Series, &uids(&["series.1", "series.2"])).unwrap();
    assert_eq!((series["series.1"], series["series.2"]), (s1 + s2, s3));
    let instances = store.file_sizes(ScopeColumn::Instance, &uids(&["sop.3"])).unwrap();
    assert_eq!(instances["sop.3"], s3);
}

#[test]
fn a_row_without_a_size_gets_one_from_its_file() {
    let (store, _dir) = open_temp();
    let meta = minimal_meta("sop.1", "1.2.840.10008.5.1.4.1.1.2", "study.1", "series.1");
    store.store_instance(&[0u8; 64], "1.2.840.10008.1.2.1", &meta).unwrap();
    let size = on_disk(&store, "sop.1");
    let forget = || store.db.get().unwrap().execute("UPDATE instances SET file_size = NULL", []).unwrap();
    let recorded = || {
        store.db.get().unwrap()
            .query_row("SELECT file_size FROM instances", [], |r| r.get::<_, Option<i64>>(0))
            .unwrap()
    };

    // By a size query …
    forget();
    let sizes = store.file_sizes(ScopeColumn::Study, &["study.1".to_string()]).unwrap();
    assert_eq!(sizes["study.1"], size);
    assert_eq!(recorded(), Some(size as i64));

    // … and by the startup reconcile.
    forget();
    store.reconcile_with_filesystem().unwrap();
    assert_eq!(recorded(), Some(size as i64));
}
