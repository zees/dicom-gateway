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
//! Pulling the indexed attributes out of an ingested DICOM dataset into an
//! [`InstanceMetadata`], plus the small string/age helpers that support it.

use anyhow::{anyhow, Result};
use dicom_core::Tag;
use dicom_object::InMemDicomObject;

use super::rows::InstanceMetadata;
use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_COLUMNS, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_DOSE_GRID_SCALING, TAG_DOSE_SUMMATION_TYPE, TAG_DOSE_TYPE,
    TAG_IMAGE_POSITION_PATIENT, TAG_INSTANCE_NUMBER, TAG_MODALITY,
    TAG_PATIENT_AGE, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PLAN_INTENT, TAG_ROWS,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_GEOMETRY, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME, TAG_RT_PLAN_TIME,
    TAG_SERIES_DATE, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER, TAG_SERIES_TIME,
    TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID,
    TAG_STRUCTURE_SET_DATE, TAG_STRUCTURE_SET_LABEL, TAG_STRUCTURE_SET_NAME, TAG_STRUCTURE_SET_TIME,
    TAG_STUDY_DATE, TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
    TAG_TREATMENT_SITE,
};

pub fn extract_instance_metadata(obj: &InMemDicomObject) -> Result<InstanceMetadata> {
    Ok(InstanceMetadata {
        sop_class_uid:           required_str(obj, TAG_SOP_CLASS_UID,       "SOPClassUID")?,
        sop_instance_uid:        required_str(obj, TAG_SOP_INSTANCE_UID,    "SOPInstanceUID")?,
        study_instance_uid:      required_str(obj, TAG_STUDY_INSTANCE_UID,  "StudyInstanceUID")?,
        series_instance_uid:     required_str(obj, TAG_SERIES_INSTANCE_UID, "SeriesInstanceUID")?,
        patient_name:            optional_str(obj, TAG_PATIENT_NAME),
        patient_id:              optional_str(obj, TAG_PATIENT_ID),
        patient_birth_date:      optional_str(obj, TAG_PATIENT_BIRTH_DATE),
        patient_sex:             optional_str(obj, TAG_PATIENT_SEX),
        patient_age:             optional_str(obj, TAG_PATIENT_AGE),
        study_date:              optional_str(obj, TAG_STUDY_DATE),
        study_time:              optional_str(obj, TAG_STUDY_TIME),
        accession_number:        optional_str(obj, TAG_ACCESSION_NUMBER),
        study_description:       optional_str(obj, TAG_STUDY_DESCRIPTION),
        study_id:                optional_str(obj, TAG_STUDY_ID),
        series_number:           optional_str(obj, TAG_SERIES_NUMBER),
        series_description:      optional_str(obj, TAG_SERIES_DESCRIPTION),
        series_date:             optional_str(obj, TAG_SERIES_DATE),
        series_time:             optional_str(obj, TAG_SERIES_TIME),
        modality:                optional_str(obj, TAG_MODALITY),
        instance_number:         optional_str(obj, TAG_INSTANCE_NUMBER),
        content_date:            optional_str(obj, TAG_CONTENT_DATE),
        content_time:            optional_str(obj, TAG_CONTENT_TIME),
        image_position_patient:  optional_str(obj, TAG_IMAGE_POSITION_PATIENT),
        rows:                    optional_str(obj, TAG_ROWS),
        cols:                    optional_str(obj, TAG_COLUMNS),
        dose_type:               optional_str(obj, TAG_DOSE_TYPE),
        dose_summation_type:     optional_str(obj, TAG_DOSE_SUMMATION_TYPE),
        dose_grid_scaling:       optional_str(obj, TAG_DOSE_GRID_SCALING),
        structure_set_label:     optional_str(obj, TAG_STRUCTURE_SET_LABEL),
        structure_set_name:      optional_str(obj, TAG_STRUCTURE_SET_NAME),
        structure_set_date:      optional_str(obj, TAG_STRUCTURE_SET_DATE),
        structure_set_time:      optional_str(obj, TAG_STRUCTURE_SET_TIME),
        rt_plan_label:           optional_str(obj, TAG_RT_PLAN_LABEL),
        rt_plan_name:            optional_str(obj, TAG_RT_PLAN_NAME),
        rt_plan_date:            optional_str(obj, TAG_RT_PLAN_DATE),
        rt_plan_time:            optional_str(obj, TAG_RT_PLAN_TIME),
        rt_plan_geometry:        optional_str(obj, TAG_RT_PLAN_GEOMETRY),
        plan_intent:             optional_str(obj, TAG_PLAN_INTENT),
        treatment_site:          optional_str(obj, TAG_TREATMENT_SITE),
    })
}

fn required_str(obj: &InMemDicomObject, tag: Tag, name: &str) -> Result<String> {
    obj.element(tag)
        .ok()
        .and_then(|e| e.value().to_str().ok().map(|s| s.trim().trim_end_matches('\0').to_string()))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Missing required DICOM tag {} ({})", tag, name))
}

fn optional_str(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let s = obj.element(tag).ok()?.value().to_str().ok()?;
    let t = s.trim().trim_end_matches('\0');
    if t.is_empty() { None } else { Some(t.to_string()) }
}

/// Derive a DICOM PatientAge (VR AS, `nnnY`) from a birth date and reference
/// date, both DICOM DA (`YYYYMMDD`). Returns `None` if either is missing or
/// unparseable, or the computed age is out of the 0–999 year range.
pub(super) fn compute_patient_age(birth_date: Option<&str>, ref_date: Option<&str>) -> Option<String> {
    use chrono::{Datelike, NaiveDate};
    let parse = |s: &str| NaiveDate::parse_from_str(s.trim(), "%Y%m%d").ok();
    let birth = birth_date.and_then(parse)?;
    let refd = ref_date.and_then(parse)?;
    let mut years = refd.year() - birth.year();
    if (refd.month(), refd.day()) < (birth.month(), birth.day()) {
        years -= 1; // birthday not yet reached in the reference year
    }
    if (0..=999).contains(&years) { Some(format!("{years:03}Y")) } else { None }
}
