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
//! Turning a stored C-FIND row back into a DICOM response dataset: emit only
//! the attributes the SCU requested, add the mandatory QR-level/UID keys, and
//! declare UTF-8 when any value carries non-ASCII text.

use anyhow::Result;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use std::collections::HashSet;

use super::metadata::compute_patient_age;
use super::rows::{InstanceRow, SeriesRow, StudyRow};
use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_BITS_ALLOCATED, TAG_COLUMNS, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_DOSE_GRID_SCALING, TAG_DOSE_SUMMATION_TYPE, TAG_DOSE_TYPE,
    TAG_IMAGE_POSITION_PATIENT, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_MODALITY,
    TAG_NUM_SERIES_INSTANCES, TAG_NUMBER_OF_FRAMES,
    TAG_PATIENT_AGE, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PLAN_INTENT, TAG_PPS_START_DATE, TAG_PPS_START_TIME, TAG_QUERY_RETRIEVE_LEVEL,
    TAG_REFERRING_PHYSICIAN_NAME, TAG_ROWS,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_GEOMETRY, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME, TAG_RT_PLAN_TIME,
    TAG_SERIES_DATE, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER, TAG_SERIES_TIME,
    TAG_SPECIFIC_CHAR_SET,
    TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID,
    TAG_STRUCTURE_SET_DATE, TAG_STRUCTURE_SET_LABEL, TAG_STRUCTURE_SET_NAME, TAG_STRUCTURE_SET_TIME,
    TAG_STUDY_DATE, TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
    TAG_TREATMENT_SITE,
};

/// Ensure a response dataset that carries non-ASCII text declares UTF-8 via
/// SpecificCharacterSet (0008,0005). Our archived strings are stored as UTF-8
/// (dicom-rs decodes on ingest per the source charset), so without this the
/// encoder would fall back to the default repertoire and mangle names like
/// "Müller" or "山田". Pure-ASCII datasets are left in the default repertoire
/// for maximum SCU compatibility. The element sorts to the front of the dataset,
/// so the stateful encoder switches to UTF-8 before writing any PN/LO value.
///
/// Text inside sequences counts too: attributes read from the files (plan 37)
/// can be sequences.
pub(super) fn declare_charset_if_non_ascii(obj: &mut InMemDicomObject) {
    fn has_non_ascii(obj: &InMemDicomObject) -> bool {
        obj.iter().any(|e| match e.items() {
            Some(items) => items.iter().any(has_non_ascii),
            None => e.value().to_str().map(|s| !s.is_ascii()).unwrap_or(false),
        })
    }
    if has_non_ascii(obj) {
        obj.put(elem_str(TAG_SPECIFIC_CHAR_SET, VR::CS, "ISO_IR 192"));
    }
}

pub fn study_row_to_cfind_dataset(row: &StudyRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    // Always include QR level and the primary UID
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_PATIENT_NAME)       { obj.put(elem_opt(TAG_PATIENT_NAME,       VR::PN, row.patient_name.as_deref())); }
    if req.contains(&TAG_PATIENT_ID)         { obj.put(elem_opt(TAG_PATIENT_ID,         VR::LO, row.patient_id.as_deref())); }
    if req.contains(&TAG_PATIENT_BIRTH_DATE) { obj.put(elem_opt(TAG_PATIENT_BIRTH_DATE, VR::DA, row.patient_birth_date.as_deref())); }
    if req.contains(&TAG_PATIENT_SEX)        { obj.put(elem_opt(TAG_PATIENT_SEX,        VR::CS, row.patient_sex.as_deref())); }
    if req.contains(&TAG_PATIENT_AGE) {
        // Prefer a stored PatientAge; otherwise derive it from birth date and study date.
        let age = row.patient_age.clone()
            .or_else(|| compute_patient_age(row.patient_birth_date.as_deref(), row.study_date.as_deref()));
        obj.put(elem_opt(TAG_PATIENT_AGE, VR::AS, age.as_deref()));
    }
    if req.contains(&TAG_STUDY_DATE)         { obj.put(elem_opt(TAG_STUDY_DATE,         VR::DA, row.study_date.as_deref())); }
    if req.contains(&TAG_STUDY_TIME)         { obj.put(elem_opt(TAG_STUDY_TIME,         VR::TM, row.study_time.as_deref())); }
    if req.contains(&TAG_ACCESSION_NUMBER)   { obj.put(elem_opt(TAG_ACCESSION_NUMBER,   VR::SH, row.accession_number.as_deref())); }
    if req.contains(&TAG_STUDY_DESCRIPTION)  { obj.put(elem_opt(TAG_STUDY_DESCRIPTION,  VR::LO, row.study_description.as_deref())); }
    if req.contains(&TAG_STUDY_ID)           { obj.put(elem_opt(TAG_STUDY_ID,           VR::SH, row.study_id.as_deref())); }
    if req.contains(&TAG_REFERRING_PHYSICIAN_NAME) {
        obj.put(elem_opt(TAG_REFERRING_PHYSICIAN_NAME, VR::PN, row.referring_physician_name.as_deref()));
    }
    if req.contains(&TAG_MODALITIES_IN_STUDY) {
        let mods: Vec<String> = row.modalities_in_study
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        obj.put(DataElement::new(TAG_MODALITIES_IN_STUDY, VR::CS, PrimitiveValue::Strs(mods.into())));
    }
    declare_charset_if_non_ascii(&mut obj);
    Ok(obj)
}

pub fn series_row_to_cfind_dataset(row: &SeriesRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "SERIES"));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,  VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_MODALITY)           { obj.put(elem_opt(TAG_MODALITY,           VR::CS, row.modality.as_deref())); }
    if req.contains(&TAG_SERIES_DESCRIPTION) { obj.put(elem_opt(TAG_SERIES_DESCRIPTION, VR::LO, row.series_description.as_deref())); }
    if req.contains(&TAG_SERIES_NUMBER)      { obj.put(elem_opt(TAG_SERIES_NUMBER,      VR::IS, row.series_number.as_deref())); }
    if req.contains(&TAG_SERIES_DATE)        { obj.put(elem_opt(TAG_SERIES_DATE,        VR::DA, row.series_date.as_deref())); }
    if req.contains(&TAG_SERIES_TIME)        { obj.put(elem_opt(TAG_SERIES_TIME,        VR::TM, row.series_time.as_deref())); }
    if req.contains(&TAG_PPS_START_DATE)     { obj.put(elem_opt(TAG_PPS_START_DATE,     VR::DA, row.pps_start_date.as_deref())); }
    if req.contains(&TAG_PPS_START_TIME)     { obj.put(elem_opt(TAG_PPS_START_TIME,     VR::TM, row.pps_start_time.as_deref())); }
    if req.contains(&TAG_NUM_SERIES_INSTANCES) {
        obj.put(elem_str(TAG_NUM_SERIES_INSTANCES, VR::IS, &row.number_of_series_related_instances.to_string()));
    }
    declare_charset_if_non_ascii(&mut obj);
    Ok(obj)
}

pub fn instance_row_to_cfind_dataset(row: &InstanceRow, req: &HashSet<Tag>) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(elem_str(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "IMAGE"));
    obj.put(elem_opt(TAG_SOP_INSTANCE_UID,     VR::UI, Some(&row.sop_instance_uid)));
    obj.put(elem_opt(TAG_SOP_CLASS_UID,        VR::UI, Some(&row.sop_class_uid)));
    obj.put(elem_opt(TAG_SERIES_INSTANCE_UID,  VR::UI, Some(&row.series_instance_uid)));
    obj.put(elem_opt(TAG_STUDY_INSTANCE_UID,   VR::UI, Some(&row.study_instance_uid)));

    if req.contains(&TAG_PATIENT_ID)             { obj.put(elem_opt(TAG_PATIENT_ID,             VR::LO, row.patient_id.as_deref())); }
    if req.contains(&TAG_INSTANCE_NUMBER)        { obj.put(elem_opt(TAG_INSTANCE_NUMBER,        VR::IS, row.instance_number.as_deref())); }
    if req.contains(&TAG_CONTENT_DATE)           { obj.put(elem_opt(TAG_CONTENT_DATE,           VR::DA, row.content_date.as_deref())); }
    if req.contains(&TAG_CONTENT_TIME)           { obj.put(elem_opt(TAG_CONTENT_TIME,           VR::TM, row.content_time.as_deref())); }
    if req.contains(&TAG_IMAGE_POSITION_PATIENT) { obj.put(elem_opt(TAG_IMAGE_POSITION_PATIENT, VR::DS, row.image_position_patient.as_deref())); }
    if req.contains(&TAG_ROWS)                   { obj.put(elem_us_opt(TAG_ROWS,    row.rows.as_deref())); }
    if req.contains(&TAG_COLUMNS)                { obj.put(elem_us_opt(TAG_COLUMNS, row.cols.as_deref())); }
    if req.contains(&TAG_NUMBER_OF_FRAMES)       { obj.put(elem_opt(TAG_NUMBER_OF_FRAMES,       VR::IS, row.number_of_frames.as_deref())); }
    if req.contains(&TAG_BITS_ALLOCATED)         { obj.put(elem_us_opt(TAG_BITS_ALLOCATED, row.bits_allocated.as_deref())); }
    if req.contains(&TAG_DOSE_TYPE)              { obj.put(elem_opt(TAG_DOSE_TYPE,              VR::CS, row.dose_type.as_deref())); }
    if req.contains(&TAG_DOSE_SUMMATION_TYPE)    { obj.put(elem_opt(TAG_DOSE_SUMMATION_TYPE,    VR::CS, row.dose_summation_type.as_deref())); }
    if req.contains(&TAG_DOSE_GRID_SCALING)      { obj.put(elem_opt(TAG_DOSE_GRID_SCALING,      VR::DS, row.dose_grid_scaling.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_LABEL)    { obj.put(elem_opt(TAG_STRUCTURE_SET_LABEL,    VR::SH, row.structure_set_label.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_NAME)     { obj.put(elem_opt(TAG_STRUCTURE_SET_NAME,     VR::LO, row.structure_set_name.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_DATE)     { obj.put(elem_opt(TAG_STRUCTURE_SET_DATE,     VR::DA, row.structure_set_date.as_deref())); }
    if req.contains(&TAG_STRUCTURE_SET_TIME)     { obj.put(elem_opt(TAG_STRUCTURE_SET_TIME,     VR::TM, row.structure_set_time.as_deref())); }
    if req.contains(&TAG_RT_PLAN_LABEL)          { obj.put(elem_opt(TAG_RT_PLAN_LABEL,          VR::SH, row.rt_plan_label.as_deref())); }
    if req.contains(&TAG_RT_PLAN_NAME)           { obj.put(elem_opt(TAG_RT_PLAN_NAME,           VR::LO, row.rt_plan_name.as_deref())); }
    if req.contains(&TAG_RT_PLAN_DATE)           { obj.put(elem_opt(TAG_RT_PLAN_DATE,           VR::DA, row.rt_plan_date.as_deref())); }
    if req.contains(&TAG_RT_PLAN_TIME)           { obj.put(elem_opt(TAG_RT_PLAN_TIME,           VR::TM, row.rt_plan_time.as_deref())); }
    if req.contains(&TAG_RT_PLAN_GEOMETRY)       { obj.put(elem_opt(TAG_RT_PLAN_GEOMETRY,       VR::CS, row.rt_plan_geometry.as_deref())); }
    if req.contains(&TAG_PLAN_INTENT)            { obj.put(elem_opt(TAG_PLAN_INTENT,            VR::CS, row.plan_intent.as_deref())); }
    if req.contains(&TAG_TREATMENT_SITE)         { obj.put(elem_opt(TAG_TREATMENT_SITE,         VR::LO, row.treatment_site.as_deref())); }
    declare_charset_if_non_ascii(&mut obj);
    Ok(obj)
}

// ── Dataset element builders ──────────────────────────────────────────────────

pub(super) fn elem_str(tag: Tag, vr: VR, value: &str) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::Str(value.to_string()))
}

fn elem_opt(tag: Tag, vr: VR, value: Option<&str>) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::Str(value.unwrap_or("").to_string()))
}

/// Build a US element from an optional stored string (e.g. "512").
/// Uses PrimitiveValue::U16 so the encoder writes exactly 2 bytes.
fn elem_us_opt(tag: Tag, value: Option<&str>) -> DataElement<InMemDicomObject> {
    match value.and_then(|s| s.trim().parse::<u16>().ok()) {
        Some(v) => DataElement::new(tag, VR::US, PrimitiveValue::from(v)),
        None    => DataElement::new(tag, VR::US, PrimitiveValue::Empty),
    }
}
