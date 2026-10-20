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
//! Maps C-FIND identifier attributes ↔ QIDO-RS query parameters.

use anyhow::Result;
use dicom_core::{header::Header, DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;

// ── DICOM tag constants ───────────────────────────────────────────────────────

// General / patient
pub const TAG_SPECIFIC_CHAR_SET: Tag = Tag(0x0008, 0x0005);
pub const TAG_QUERY_RETRIEVE_LEVEL: Tag = Tag(0x0008, 0x0052);
pub const TAG_PATIENT_NAME: Tag = Tag(0x0010, 0x0010);
pub const TAG_PATIENT_ID: Tag = Tag(0x0010, 0x0020);
pub const TAG_PATIENT_BIRTH_DATE: Tag = Tag(0x0010, 0x0030);
pub const TAG_PATIENT_SEX: Tag = Tag(0x0010, 0x0040);
pub const TAG_PATIENT_AGE: Tag = Tag(0x0010, 0x1010);

// Study
pub const TAG_STUDY_DATE: Tag = Tag(0x0008, 0x0020);
pub const TAG_STUDY_TIME: Tag = Tag(0x0008, 0x0030);
pub const TAG_ACCESSION_NUMBER: Tag = Tag(0x0008, 0x0050);
pub const TAG_MODALITIES_IN_STUDY: Tag = Tag(0x0008, 0x0061);
pub const TAG_STUDY_DESCRIPTION: Tag = Tag(0x0008, 0x1030);
pub const TAG_STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);
pub const TAG_STUDY_ID: Tag = Tag(0x0020, 0x0010);
pub const TAG_REFERRING_PHYSICIAN_NAME: Tag = Tag(0x0008, 0x0090);
//pub const TAG_NUM_STUDY_SERIES: Tag = Tag(0x0020, 0x1206);
//pub const TAG_NUM_STUDY_INSTANCES: Tag = Tag(0x0020, 0x1208);

// Series
pub const TAG_SERIES_DATE: Tag = Tag(0x0008, 0x0021);
pub const TAG_SERIES_TIME: Tag = Tag(0x0008, 0x0031);
pub const TAG_MODALITY: Tag = Tag(0x0008, 0x0060);
pub const TAG_SERIES_DESCRIPTION: Tag = Tag(0x0008, 0x103E);
pub const TAG_SERIES_INSTANCE_UID: Tag = Tag(0x0020, 0x000E);
pub const TAG_SERIES_NUMBER: Tag = Tag(0x0020, 0x0011);
pub const TAG_NUM_SERIES_INSTANCES: Tag = Tag(0x0020, 0x1209);
pub const TAG_PPS_START_DATE: Tag = Tag(0x0040, 0x0244);
pub const TAG_PPS_START_TIME: Tag = Tag(0x0040, 0x0245);

// Instance
pub const TAG_SOP_CLASS_UID: Tag = Tag(0x0008, 0x0016);
pub const TAG_SOP_INSTANCE_UID: Tag = Tag(0x0008, 0x0018);
pub const TAG_CONTENT_DATE: Tag = Tag(0x0008, 0x0023);
pub const TAG_CONTENT_TIME: Tag = Tag(0x0008, 0x0033);
pub const TAG_INSTANCE_NUMBER: Tag = Tag(0x0020, 0x0013);
pub const TAG_IMAGE_POSITION_PATIENT: Tag = Tag(0x0020, 0x0032);
pub const TAG_ROWS: Tag = Tag(0x0028, 0x0010);
pub const TAG_COLUMNS: Tag = Tag(0x0028, 0x0011);
pub const TAG_NUMBER_OF_FRAMES: Tag = Tag(0x0028, 0x0008);
pub const TAG_BITS_ALLOCATED: Tag = Tag(0x0028, 0x0100);

// RT Dose
pub const TAG_DOSE_TYPE: Tag = Tag(0x3004, 0x0004);
pub const TAG_DOSE_SUMMATION_TYPE: Tag = Tag(0x3004, 0x0006);
pub const TAG_DOSE_GRID_SCALING: Tag = Tag(0x3004, 0x000A);

// RT Structure Set
pub const TAG_STRUCTURE_SET_LABEL: Tag = Tag(0x3006, 0x0002);
pub const TAG_STRUCTURE_SET_NAME: Tag = Tag(0x3006, 0x0004);
pub const TAG_STRUCTURE_SET_DATE: Tag = Tag(0x3006, 0x0008);
pub const TAG_STRUCTURE_SET_TIME: Tag = Tag(0x3006, 0x0009);

// RT Plan
pub const TAG_RT_PLAN_LABEL: Tag = Tag(0x300A, 0x0002);
pub const TAG_RT_PLAN_NAME: Tag = Tag(0x300A, 0x0003);
pub const TAG_RT_PLAN_DATE: Tag = Tag(0x300A, 0x0004);
pub const TAG_RT_PLAN_TIME: Tag = Tag(0x300A, 0x0006);
pub const TAG_RT_PLAN_GEOMETRY: Tag = Tag(0x300A, 0x0007);
pub const TAG_PLAN_INTENT: Tag = Tag(0x300A, 0x000A);
pub const TAG_TREATMENT_SITE: Tag = Tag(0x3010, 0x0077);

/// Return `true` if a C-FIND attribute value should be used as a QIDO filter.
/// Empty strings and bare wildcards are "requesting the attribute" without filtering.
fn is_filter_value(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty() && v != "*"
}

// ── C-FIND identifier → QIDO query parameters ─────────────────────────────────

/// Extract QIDO-RS filter parameters from a C-FIND identifier dataset.
///
/// Returns `(Tag, value)` pairs used as QIDO-RS query filters.
/// Tags whose value is empty or `"*"` are omitted (they request the attribute without filtering).
pub fn cfind_to_qido_params(identifier: &InMemDicomObject) -> Vec<(Tag, String)> {
    let tags_to_check = [
        TAG_PATIENT_NAME,
        TAG_PATIENT_ID,
        TAG_PATIENT_BIRTH_DATE,
        TAG_PATIENT_SEX,
        TAG_STUDY_DATE,
        TAG_STUDY_TIME,
        TAG_ACCESSION_NUMBER,
        TAG_MODALITIES_IN_STUDY,
        TAG_STUDY_DESCRIPTION,
        TAG_STUDY_INSTANCE_UID,
        TAG_STUDY_ID,
        TAG_MODALITY,
        TAG_SERIES_DESCRIPTION,
        TAG_SERIES_INSTANCE_UID,
        TAG_SERIES_NUMBER,
        TAG_SOP_CLASS_UID,
        TAG_SOP_INSTANCE_UID,
        TAG_INSTANCE_NUMBER,
    ];

    tags_to_check
        .iter()
        .filter_map(|tag| {
            let elem = identifier.element(*tag).ok()?;
            let value = elem.value().to_str().ok()?;
            if is_filter_value(&value) {
                Some((*tag, value.trim().to_string()))
            } else {
                None
            }
        })
        .collect()
}

/// Tags the C-FIND identifier requests without filtering on them (empty or
/// bare-wildcard value), mapped to QIDO-RS `includefield` parameters so the
/// response carries the attributes the SCU asked for — not just the server's
/// default attribute set. Unlike [`cfind_to_qido_params`], this walks every
/// identifier element, so attributes outside the known filter list (e.g.
/// NumberOfSeriesRelatedInstances) are requested too.
///
/// QueryRetrieveLevel and SpecificCharacterSet are query mechanics, not
/// return keys; sequence elements are skipped (no string value to inspect).
pub fn cfind_to_qido_include_fields(identifier: &InMemDicomObject) -> Vec<Tag> {
    identifier
        .iter()
        .filter(|e| {
            e.tag() != TAG_QUERY_RETRIEVE_LEVEL
                && e.tag() != TAG_SPECIFIC_CHAR_SET
                && e.vr() != VR::SQ
        })
        .filter(|e| {
            e.value()
                .to_str()
                .map(|v| !is_filter_value(&v))
                .unwrap_or(false)
        })
        .map(|e| e.tag())
        .collect()
}

// ── QIDO match → C-FIND response dataset ─────────────────────────────────────

/// Prepare a C-FIND response dataset from a QIDO-RS match object.
///
/// The `match_obj` was already parsed from DICOMweb JSON by `dicom-json` into
/// an `InMemDicomObject`.  We clone it and insert (or overwrite) the mandatory
/// `QueryRetrieveLevel` attribute.
pub fn qido_match_to_cfind_dataset(
    match_obj: &InMemDicomObject,
    query_level: &str,
) -> Result<InMemDicomObject> {
    let mut obj = match_obj.clone();
    obj.put(DataElement::new(
        TAG_QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::Str(query_level.to_string()),
    ));
    Ok(obj)
}

// ── Query level extraction ────────────────────────────────────────────────────

/// Extract the QueryRetrieveLevel string from a C-FIND identifier.
pub fn query_level(identifier: &InMemDicomObject) -> Option<String> {
    identifier
        .element(TAG_QUERY_RETRIEVE_LEVEL)
        .ok()?
        .value()
        .to_str()
        .ok()
        .map(|s| s.trim().to_string())
}

// ── UID lists ────────────────────────────────────────────────────────────────

/// A retrieve identifier whose unique key is a list of UIDs — allowed at
/// every level (PS3.4 C.4.2.2.1, C.4.3.2.1), and what a split C-GET sends —
/// as one identifier per UID. Anything else comes back as it is.
///
/// Read as one value, a list names no instance, so the retrieve would find
/// nothing and still report success.
pub fn split_uid_list(identifier: &InMemDicomObject, level: &str) -> Vec<InMemDicomObject> {
    let key = match level.trim().to_ascii_uppercase().as_str() {
        "SERIES" => TAG_SERIES_INSTANCE_UID,
        "IMAGE" | "INSTANCE" => TAG_SOP_INSTANCE_UID,
        _ => TAG_STUDY_INSTANCE_UID,
    };
    let uids: Vec<String> = match identifier.element(key).ok().and_then(|e| e.value().to_multi_str().ok()) {
        Some(values) => values
            .iter()
            .flat_map(|v| v.split('\\'))
            .map(|uid| uid.trim().trim_end_matches('\0').to_string())
            .filter(|uid| !uid.is_empty())
            .collect(),
        None => Vec::new(),
    };
    if uids.len() <= 1 {
        return vec![identifier.clone()];
    }
    uids.into_iter()
        .map(|uid| {
            let mut one = identifier.clone();
            one.put(DataElement::new(key, VR::UI, PrimitiveValue::from(uid)));
            one
        })
        .collect()
}

// ── C-GET identifier UID extraction ──────────────────────────────────────────

/// Extract `(StudyInstanceUID, SeriesInstanceUID, SOPInstanceUID)` from a
/// C-GET identifier dataset.  Returns `None` for any UID that is absent or empty.
pub fn cget_uids(
    identifier: &InMemDicomObject,
) -> (Option<String>, Option<String>, Option<String>) {
    (
        uid_value(identifier, TAG_STUDY_INSTANCE_UID),
        uid_value(identifier, TAG_SERIES_INSTANCE_UID),
        uid_value(identifier, TAG_SOP_INSTANCE_UID),
    )
}

fn uid_value(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    obj.element(tag)
        .ok()?
        .value()
        .to_str()
        .ok()
        .map(|s| s.trim().trim_end_matches('\0').to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{DataElement, PrimitiveValue, VR};
    use dicom_object::InMemDicomObject;

    fn obj_with(pairs: &[(Tag, VR, &str)]) -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, vr, val) in pairs {
            obj.put(DataElement::new(*tag, *vr, PrimitiveValue::Str(val.to_string())));
        }
        obj
    }

    // ── cfind_to_qido_params ──────────────────────────────────────────────────

    #[test]
    fn cfind_to_qido_params_nonempty_values_included() {
        let obj = obj_with(&[
            (TAG_PATIENT_NAME, VR::PN, "Doe^John"),
            (TAG_STUDY_DATE, VR::DA, "20240101"),
        ]);
        let params = cfind_to_qido_params(&obj);
        assert!(params.iter().any(|(t, v)| *t == TAG_PATIENT_NAME && v == "Doe^John"));
        assert!(params.iter().any(|(t, v)| *t == TAG_STUDY_DATE && v == "20240101"));
    }

    #[test]
    fn cfind_to_qido_params_empty_and_wildcard_omitted() {
        let obj = obj_with(&[
            (TAG_PATIENT_NAME, VR::PN, ""),  // empty → omit
            (TAG_PATIENT_ID, VR::LO, "*"),   // bare wildcard → omit
            (TAG_STUDY_DATE, VR::DA, "20240101"),
        ]);
        let params = cfind_to_qido_params(&obj);
        assert!(!params.iter().any(|(t, _)| *t == TAG_PATIENT_NAME));
        assert!(!params.iter().any(|(t, _)| *t == TAG_PATIENT_ID));
        assert!(params.iter().any(|(t, _)| *t == TAG_STUDY_DATE));
    }

    #[test]
    fn cfind_to_qido_params_series_level_includes_study_and_series_uid() {
        let obj = obj_with(&[
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (TAG_SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (TAG_MODALITY, VR::CS, "CT"),
        ]);
        let params = cfind_to_qido_params(&obj);
        assert!(params.iter().any(|(t, v)| *t == TAG_STUDY_INSTANCE_UID && v == "1.2.3"));
        assert!(params.iter().any(|(t, v)| *t == TAG_SERIES_INSTANCE_UID && v == "1.2.3.4"));
        assert!(params.iter().any(|(t, v)| *t == TAG_MODALITY && v == "CT"));
    }

    #[test]
    fn cfind_to_qido_params_absent_tag_not_in_output() {
        let obj = InMemDicomObject::new_empty();
        assert!(cfind_to_qido_params(&obj).is_empty());
    }

    // ── cfind_to_qido_include_fields ──────────────────────────────────────────

    #[test]
    fn include_fields_covers_requested_but_empty_attributes() {
        let obj = obj_with(&[
            (TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY"),  // mechanics → excluded
            (TAG_PATIENT_NAME, VR::PN, "Doe^John"),       // filter → excluded
            (TAG_STUDY_DESCRIPTION, VR::LO, ""),          // requested → included
            (TAG_MODALITIES_IN_STUDY, VR::CS, "*"),       // bare wildcard → included
            (TAG_NUM_SERIES_INSTANCES, VR::IS, ""),       // outside filter list → included
        ]);
        let includes = cfind_to_qido_include_fields(&obj);
        assert!(!includes.contains(&TAG_QUERY_RETRIEVE_LEVEL));
        assert!(!includes.contains(&TAG_PATIENT_NAME));
        assert!(includes.contains(&TAG_STUDY_DESCRIPTION));
        assert!(includes.contains(&TAG_MODALITIES_IN_STUDY));
        assert!(includes.contains(&TAG_NUM_SERIES_INSTANCES));
    }

    #[test]
    fn include_fields_empty_identifier_yields_none() {
        assert!(cfind_to_qido_include_fields(&InMemDicomObject::new_empty()).is_empty());
    }

    // ── qido_match_to_cfind_dataset ───────────────────────────────────────────

    #[test]
    fn qido_match_to_cfind_dataset_adds_query_retrieve_level() {
        let obj = obj_with(&[(TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3")]);
        let result = qido_match_to_cfind_dataset(&obj, "STUDY").unwrap();
        let level = result.element(TAG_QUERY_RETRIEVE_LEVEL).unwrap();
        assert_eq!(level.value().to_str().unwrap().trim(), "STUDY");
    }

    #[test]
    fn qido_match_to_cfind_dataset_preserves_existing_tags() {
        let obj = obj_with(&[
            (TAG_PATIENT_NAME, VR::PN, "Doe^John"),
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
        ]);
        let result = qido_match_to_cfind_dataset(&obj, "STUDY").unwrap();
        let name = result.element(TAG_PATIENT_NAME).unwrap();
        assert_eq!(name.value().to_str().unwrap().trim(), "Doe^John");
    }

    #[test]
    fn qido_match_to_cfind_dataset_does_not_mutate_source() {
        let obj = obj_with(&[(TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3")]);
        let _ = qido_match_to_cfind_dataset(&obj, "STUDY").unwrap();
        // Source object must not have QueryRetrieveLevel inserted
        assert!(obj.element(TAG_QUERY_RETRIEVE_LEVEL).is_err());
    }

    // ── query_level ───────────────────────────────────────────────────────────

    #[test]
    fn query_level_extracts_study() {
        let obj = obj_with(&[(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "STUDY")]);
        assert_eq!(query_level(&obj).as_deref(), Some("STUDY"));
    }

    #[test]
    fn query_level_extracts_series() {
        let obj = obj_with(&[(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "SERIES")]);
        assert_eq!(query_level(&obj).as_deref(), Some("SERIES"));
    }

    #[test]
    fn query_level_extracts_image() {
        let obj = obj_with(&[(TAG_QUERY_RETRIEVE_LEVEL, VR::CS, "IMAGE")]);
        assert_eq!(query_level(&obj).as_deref(), Some("IMAGE"));
    }

    #[test]
    fn query_level_returns_none_when_absent() {
        assert!(query_level(&InMemDicomObject::new_empty()).is_none());
    }

    // ── cget_uids ─────────────────────────────────────────────────────────────

    #[test]
    fn cget_uids_all_three_present() {
        let obj = obj_with(&[
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (TAG_SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (TAG_SOP_INSTANCE_UID, VR::UI, "1.2.3.4.5"),
        ]);
        let (study, series, sop) = cget_uids(&obj);
        assert_eq!(study.as_deref(), Some("1.2.3"));
        assert_eq!(series.as_deref(), Some("1.2.3.4"));
        assert_eq!(sop.as_deref(), Some("1.2.3.4.5"));
    }

    #[test]
    fn cget_uids_study_only_others_none() {
        let obj = obj_with(&[(TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3")]);
        let (study, series, sop) = cget_uids(&obj);
        assert_eq!(study.as_deref(), Some("1.2.3"));
        assert!(series.is_none());
        assert!(sop.is_none());
    }

    #[test]
    fn cget_uids_empty_uid_treated_as_absent() {
        let obj = obj_with(&[
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (TAG_SERIES_INSTANCE_UID, VR::UI, ""),
        ]);
        let (study, series, _) = cget_uids(&obj);
        assert_eq!(study.as_deref(), Some("1.2.3"));
        assert!(series.is_none());
    }

    #[test]
    fn a_uid_list_splits_into_one_identifier_per_uid() {
        let obj = obj_with(&[
            (TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"),
            (TAG_SERIES_INSTANCE_UID, VR::UI, "1.2.3.4"),
            (TAG_SOP_INSTANCE_UID, VR::UI, "1.2.3.4.5\\1.2.3.4.6\\ 1.2.3.4.7\0"),
        ]);
        let split = split_uid_list(&obj, "IMAGE");
        let sops: Vec<_> = split.iter().map(|o| cget_uids(o).2.unwrap()).collect();
        assert_eq!(sops, ["1.2.3.4.5", "1.2.3.4.6", "1.2.3.4.7"]);
        assert!(split.iter().all(|o| cget_uids(o).1.as_deref() == Some("1.2.3.4")), "the other keys are kept");

        // The list is the level's own key only.
        let series = obj_with(&[(TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3"), (TAG_SERIES_INSTANCE_UID, VR::UI, "1.1\\1.2")]);
        assert_eq!(split_uid_list(&series, "SERIES").len(), 2);
        assert_eq!(split_uid_list(&series, "STUDY").len(), 1);
        assert_eq!(split_uid_list(&obj_with(&[(TAG_STUDY_INSTANCE_UID, VR::UI, "1.2.3")]), "STUDY").len(), 1);
    }

    #[test]
    fn cget_uids_all_absent() {
        let (study, series, sop) = cget_uids(&InMemDicomObject::new_empty());
        assert!(study.is_none());
        assert!(series.is_none());
        assert!(sop.is_none());
    }
}
