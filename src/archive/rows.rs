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
//! Plain data types exchanged across the archive's public API: the per-level
//! C-FIND result rows, the metadata extracted from an ingested dataset, the
//! C-FIND filter set, and the persisted FHIR subscription row.

use std::path::PathBuf;

pub struct StudyRow {
    pub study_instance_uid: String,
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub patient_age: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub modalities_in_study: Option<String>,
    pub referring_physician_name: Option<String>,
}

pub struct SeriesRow {
    pub series_instance_uid: String,
    pub study_instance_uid: String,
    pub modality: Option<String>,
    pub series_description: Option<String>,
    pub series_number: Option<String>,
    pub series_date: Option<String>,
    pub series_time: Option<String>,
    pub pps_start_date: Option<String>,
    pub pps_start_time: Option<String>,
    pub number_of_series_related_instances: i64,
}

pub struct InstanceRow {
    pub sop_instance_uid: String,
    pub sop_class_uid: String,
    pub series_instance_uid: String,
    pub study_instance_uid: String,
    pub patient_id: Option<String>,
    pub instance_number: Option<String>,
    pub content_date: Option<String>,
    pub content_time: Option<String>,
    pub image_position_patient: Option<String>,
    pub rows: Option<String>,
    pub cols: Option<String>,
    /// Number of Frames and Bits Allocated: PS3.18 default return keys of a
    /// QIDO-RS instance search.
    pub number_of_frames: Option<String>,
    pub bits_allocated: Option<String>,
    // RT Dose
    pub dose_type: Option<String>,
    pub dose_summation_type: Option<String>,
    pub dose_grid_scaling: Option<String>,
    // RT Structure Set
    pub structure_set_label: Option<String>,
    pub structure_set_name: Option<String>,
    pub structure_set_date: Option<String>,
    pub structure_set_time: Option<String>,
    // RT Plan
    pub rt_plan_label: Option<String>,
    pub rt_plan_name: Option<String>,
    pub rt_plan_date: Option<String>,
    pub rt_plan_time: Option<String>,
    pub rt_plan_geometry: Option<String>,
    pub plan_intent: Option<String>,
    pub treatment_site: Option<String>,
    // Where the instance is, for attributes read from the file (plan 37).
    pub file_path: String,
    pub transfer_syntax: String,
    pub file_size: Option<i64>,
}

pub struct StoredInstance {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub file_path: PathBuf,
    pub transfer_syntax: String,
}

#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct InstanceMetadata {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    /// Issuer of Patient ID `(0010,0021)`: the system that assigned the ID.
    pub issuer_of_patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub patient_age: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub referring_physician_name: Option<String>,
    pub series_number: Option<String>,
    pub series_description: Option<String>,
    pub series_date: Option<String>,
    pub series_time: Option<String>,
    /// Performed Procedure Step Start Date and Time `(0040,0244/0245)`.
    pub pps_start_date: Option<String>,
    pub pps_start_time: Option<String>,
    pub modality: Option<String>,
    pub instance_number: Option<String>,
    pub content_date: Option<String>,
    pub content_time: Option<String>,
    pub image_position_patient: Option<String>,
    pub rows: Option<String>,
    pub cols: Option<String>,
    pub number_of_frames: Option<String>,
    pub bits_allocated: Option<String>,
    // RT Dose
    pub dose_type: Option<String>,
    pub dose_summation_type: Option<String>,
    pub dose_grid_scaling: Option<String>,
    // RT Structure Set
    pub structure_set_label: Option<String>,
    pub structure_set_name: Option<String>,
    pub structure_set_date: Option<String>,
    pub structure_set_time: Option<String>,
    // RT Plan
    pub rt_plan_label: Option<String>,
    pub rt_plan_name: Option<String>,
    pub rt_plan_date: Option<String>,
    pub rt_plan_time: Option<String>,
    pub rt_plan_geometry: Option<String>,
    pub plan_intent: Option<String>,
    pub treatment_site: Option<String>,
}

#[derive(Default)]
pub struct CfindFilters {
    pub patient_name: Option<String>,
    pub patient_id: Option<String>,
    pub patient_birth_date: Option<String>,
    pub patient_sex: Option<String>,
    pub study_date: Option<String>,
    pub study_time: Option<String>,
    pub accession_number: Option<String>,
    pub study_description: Option<String>,
    pub study_id: Option<String>,
    pub study_instance_uid: Option<String>,
    pub referring_physician_name: Option<String>,
    pub modality: Option<String>,
    /// Study level: the study holds an instance of any listed modality.
    pub modalities_in_study: Option<String>,
    pub series_description: Option<String>,
    pub series_instance_uid: Option<String>,
    pub series_number: Option<String>,
    pub series_date: Option<String>,
    pub series_time: Option<String>,
    pub pps_start_date: Option<String>,
    pub pps_start_time: Option<String>,
    pub sop_class_uid: Option<String>,
    pub sop_instance_uid: Option<String>,
    pub instance_number: Option<String>,
}

/// Result of a [`ArchiveStore::reconcile_with_filesystem`](super::ArchiveStore::reconcile_with_filesystem) pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileStats {
    /// Files found on disk and newly indexed in the DB.
    pub added: usize,
    /// DB rows removed because their file no longer exists.
    pub pruned: usize,
    /// Files that could not be read/decoded (logged, scan continued).
    pub errors: usize,
}

#[derive(Clone)]
pub struct SubscriptionRow {
    pub id:            String,
    pub status:        String,
    pub criteria:      String,
    pub reason:        String,
    pub endpoint:      String,
    pub payload_type:  String,
    pub headers:       String,  // JSON array of "Name: Value" strings
    pub created_at:    i64,
    pub error_message: Option<String>,
}
