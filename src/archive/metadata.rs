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

use super::modify::TAG_ISSUER_OF_PATIENT_ID;
use super::rows::InstanceMetadata;
use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_BITS_ALLOCATED, TAG_COLUMNS, TAG_CONTENT_DATE, TAG_CONTENT_TIME,
    TAG_DOSE_GRID_SCALING, TAG_DOSE_SUMMATION_TYPE, TAG_DOSE_TYPE,
    TAG_IMAGE_POSITION_PATIENT, TAG_INSTANCE_NUMBER, TAG_MODALITY, TAG_NUMBER_OF_FRAMES,
    TAG_PATIENT_AGE, TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PLAN_INTENT, TAG_PPS_START_DATE, TAG_PPS_START_TIME, TAG_REFERRING_PHYSICIAN_NAME, TAG_ROWS,
    TAG_RT_PLAN_DATE, TAG_RT_PLAN_GEOMETRY, TAG_RT_PLAN_LABEL, TAG_RT_PLAN_NAME, TAG_RT_PLAN_TIME,
    TAG_SERIES_DATE, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER, TAG_SERIES_TIME,
    TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID,
    TAG_STRUCTURE_SET_DATE, TAG_STRUCTURE_SET_LABEL, TAG_STRUCTURE_SET_NAME, TAG_STRUCTURE_SET_TIME,
    TAG_STUDY_DATE, TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
    TAG_TREATMENT_SITE,
};

/// Every tag `extract_instance_metadata` reads — the `wanted` set for a
/// sparse dataset read. All of them sort before PixelData `(7FE0,0010)`;
/// the highest is `TAG_TREATMENT_SITE` `(3010,0077)`, which doubles as the
/// sparse read's stop tag.
pub(crate) const ARCHIVE_INDEXED_TAGS: &[Tag] = &[
    TAG_SOP_CLASS_UID,
    TAG_SOP_INSTANCE_UID,
    TAG_STUDY_INSTANCE_UID,
    TAG_SERIES_INSTANCE_UID,
    TAG_PATIENT_NAME,
    TAG_PATIENT_ID,
    TAG_ISSUER_OF_PATIENT_ID,
    TAG_PATIENT_BIRTH_DATE,
    TAG_PATIENT_SEX,
    TAG_PATIENT_AGE,
    TAG_STUDY_DATE,
    TAG_STUDY_TIME,
    TAG_ACCESSION_NUMBER,
    TAG_STUDY_DESCRIPTION,
    TAG_STUDY_ID,
    TAG_REFERRING_PHYSICIAN_NAME,
    TAG_SERIES_NUMBER,
    TAG_SERIES_DESCRIPTION,
    TAG_SERIES_DATE,
    TAG_SERIES_TIME,
    TAG_PPS_START_DATE,
    TAG_PPS_START_TIME,
    TAG_MODALITY,
    TAG_INSTANCE_NUMBER,
    TAG_CONTENT_DATE,
    TAG_CONTENT_TIME,
    TAG_IMAGE_POSITION_PATIENT,
    TAG_NUMBER_OF_FRAMES,
    TAG_ROWS,
    TAG_COLUMNS,
    TAG_BITS_ALLOCATED,
    TAG_DOSE_TYPE,
    TAG_DOSE_SUMMATION_TYPE,
    TAG_DOSE_GRID_SCALING,
    TAG_STRUCTURE_SET_LABEL,
    TAG_STRUCTURE_SET_NAME,
    TAG_STRUCTURE_SET_DATE,
    TAG_STRUCTURE_SET_TIME,
    TAG_RT_PLAN_LABEL,
    TAG_RT_PLAN_NAME,
    TAG_RT_PLAN_DATE,
    TAG_RT_PLAN_TIME,
    TAG_RT_PLAN_GEOMETRY,
    TAG_PLAN_INTENT,
    TAG_TREATMENT_SITE,
];

/// Extract the indexed metadata from a dataset object.
///
/// Works on a full parse or on the sparse object produced by
/// `read_sparse_dataset(bytes, ts, ARCHIVE_INDEXED_TAGS, TAG_TREATMENT_SITE)`
/// — the required-UID validation applies either way.
pub fn extract_instance_metadata(obj: &InMemDicomObject) -> Result<InstanceMetadata> {
    Ok(InstanceMetadata {
        sop_class_uid:           required_str(obj, TAG_SOP_CLASS_UID,       "SOPClassUID")?,
        sop_instance_uid:        required_str(obj, TAG_SOP_INSTANCE_UID,    "SOPInstanceUID")?,
        study_instance_uid:      required_str(obj, TAG_STUDY_INSTANCE_UID,  "StudyInstanceUID")?,
        series_instance_uid:     required_str(obj, TAG_SERIES_INSTANCE_UID, "SeriesInstanceUID")?,
        patient_name:            optional_str(obj, TAG_PATIENT_NAME),
        patient_id:              optional_str(obj, TAG_PATIENT_ID),
        issuer_of_patient_id:    optional_str(obj, TAG_ISSUER_OF_PATIENT_ID),
        patient_birth_date:      optional_str(obj, TAG_PATIENT_BIRTH_DATE),
        patient_sex:             optional_str(obj, TAG_PATIENT_SEX),
        patient_age:             optional_str(obj, TAG_PATIENT_AGE),
        study_date:              optional_str(obj, TAG_STUDY_DATE),
        study_time:              optional_str(obj, TAG_STUDY_TIME),
        accession_number:        optional_str(obj, TAG_ACCESSION_NUMBER),
        study_description:       optional_str(obj, TAG_STUDY_DESCRIPTION),
        study_id:                optional_str(obj, TAG_STUDY_ID),
        referring_physician_name: optional_str(obj, TAG_REFERRING_PHYSICIAN_NAME),
        series_number:           optional_str(obj, TAG_SERIES_NUMBER),
        series_description:      optional_str(obj, TAG_SERIES_DESCRIPTION),
        series_date:             optional_str(obj, TAG_SERIES_DATE),
        series_time:             optional_str(obj, TAG_SERIES_TIME),
        pps_start_date:          optional_str(obj, TAG_PPS_START_DATE),
        pps_start_time:          optional_str(obj, TAG_PPS_START_TIME),
        modality:                optional_str(obj, TAG_MODALITY),
        instance_number:         optional_str(obj, TAG_INSTANCE_NUMBER),
        content_date:            optional_str(obj, TAG_CONTENT_DATE),
        content_time:            optional_str(obj, TAG_CONTENT_TIME),
        image_position_patient:  optional_str(obj, TAG_IMAGE_POSITION_PATIENT),
        rows:                    optional_str(obj, TAG_ROWS),
        cols:                    optional_str(obj, TAG_COLUMNS),
        number_of_frames:        optional_str(obj, TAG_NUMBER_OF_FRAMES),
        bits_allocated:          optional_str(obj, TAG_BITS_ALLOCATED),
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

#[cfg(test)]
mod tests {
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN;

    use super::*;
    use crate::dimse::scp::pdu::read_sparse_dataset;

    /// The sparse read must yield metadata identical to a full parse — for a
    /// dataset carrying every indexed attribute plus a large PixelData that
    /// the sparse read never touches.
    #[test]
    fn sparse_and_full_parse_extract_identical_metadata() {
        let mut obj = InMemDicomObject::new_empty();
        let str_tags: &[(Tag, VR, &str)] = &[
            (TAG_SOP_CLASS_UID, VR::UI, "1.2.840.10008.5.1.4.1.1.481.3"),
            (TAG_SOP_INSTANCE_UID, VR::UI, "1.2.3.4.5"),
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (TAG_SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (TAG_PATIENT_NAME, VR::PN, "Doe^Jane"),
            (TAG_PATIENT_ID, VR::LO, "P042"),
            (TAG_PATIENT_BIRTH_DATE, VR::DA, "19700101"),
            (TAG_PATIENT_SEX, VR::CS, "F"),
            (TAG_STUDY_DATE, VR::DA, "20260101"),
            (TAG_STUDY_TIME, VR::TM, "120000"),
            (TAG_ACCESSION_NUMBER, VR::SH, "ACC1"),
            (TAG_REFERRING_PHYSICIAN_NAME, VR::PN, "Smith^Anna"),
            (TAG_PPS_START_DATE, VR::DA, "20260102"),
            (TAG_PPS_START_TIME, VR::TM, "083000"),
            (TAG_STUDY_DESCRIPTION, VR::LO, "RT planning"),
            (TAG_MODALITY, VR::CS, "RTSTRUCT"),
            (TAG_SERIES_NUMBER, VR::IS, "3"),
            (TAG_INSTANCE_NUMBER, VR::IS, "7"),
            (TAG_STRUCTURE_SET_LABEL, VR::SH, "SS1"),
            (TAG_RT_PLAN_LABEL, VR::SH, "PLAN1"),
            (TAG_TREATMENT_SITE, VR::LO, "PELVIS"),
        ];
        for (tag, vr, val) in str_tags {
            obj.put(DataElement::new(*tag, *vr, PrimitiveValue::Str(val.to_string())));
        }
        obj.put(DataElement::new(
            Tag(0x7FE0, 0x0010),
            VR::OB,
            PrimitiveValue::from(vec![0u8; 100_000]),
        ));

        let ts = EXPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut bytes = Vec::new();
        obj.write_dataset_with_ts(&mut bytes, &ts).expect("encode");

        let full = InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(&bytes), &ts)
            .expect("full parse");
        let sparse = read_sparse_dataset(
            &bytes,
            EXPLICIT_VR_LITTLE_ENDIAN.uid(),
            ARCHIVE_INDEXED_TAGS,
            TAG_TREATMENT_SITE,
        )
        .expect("sparse read");

        assert_eq!(
            extract_instance_metadata(&sparse).expect("sparse metadata"),
            extract_instance_metadata(&full).expect("full metadata"),
        );
    }

    /// The sparse read must honour SpecificCharacterSet: (0008,0005) is
    /// always read (never skipped), which is what switches the decoder's
    /// text codec for subsequent PN/LO values.
    #[test]
    fn sparse_read_decodes_non_ascii_name_via_charset() {
        use crate::dimse::scp::mapping::TAG_SPECIFIC_CHAR_SET;
        use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(TAG_SPECIFIC_CHAR_SET, VR::CS, PrimitiveValue::Str("ISO_IR 192".to_string())));
        obj.put(DataElement::new(TAG_SOP_CLASS_UID, VR::UI, PrimitiveValue::Str("1.2.3".to_string())));
        obj.put(DataElement::new(TAG_SOP_INSTANCE_UID, VR::UI, PrimitiveValue::Str("1.2.3.4".to_string())));
        obj.put(DataElement::new(TAG_STUDY_INSTANCE_UID, VR::UI, PrimitiveValue::Str("1.2.3.5".to_string())));
        obj.put(DataElement::new(TAG_SERIES_INSTANCE_UID, VR::UI, PrimitiveValue::Str("1.2.3.6".to_string())));
        obj.put(DataElement::new(TAG_PATIENT_NAME, VR::PN, PrimitiveValue::Str("M\u{fc}ller^Hans".to_string())));

        let ts = IMPLICIT_VR_LITTLE_ENDIAN.erased();
        let mut buf = Vec::new();
        obj.write_dataset_with_ts(&mut buf, &ts).unwrap();

        let sparse = read_sparse_dataset(
            &buf,
            IMPLICIT_VR_LITTLE_ENDIAN.uid(),
            ARCHIVE_INDEXED_TAGS,
            TAG_TREATMENT_SITE,
        )
        .unwrap();
        let meta = extract_instance_metadata(&sparse).unwrap();
        assert_eq!(meta.patient_name.as_deref(), Some("M\u{fc}ller^Hans"));
    }
}
