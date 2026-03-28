//! Maps C-FIND identifier attributes ↔ QIDO-RS query parameters.

use anyhow::Result;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use std::collections::HashMap;

// ── DICOM tag constants ───────────────────────────────────────────────────────

// General / patient
#[allow(dead_code)]
pub const TAG_SPECIFIC_CHAR_SET: Tag = Tag(0x0008, 0x0005);
pub const TAG_QUERY_RETRIEVE_LEVEL: Tag = Tag(0x0008, 0x0052);
pub const TAG_PATIENT_NAME: Tag = Tag(0x0010, 0x0010);
pub const TAG_PATIENT_ID: Tag = Tag(0x0010, 0x0020);
pub const TAG_PATIENT_BIRTH_DATE: Tag = Tag(0x0010, 0x0030);
pub const TAG_PATIENT_SEX: Tag = Tag(0x0010, 0x0040);

// Study
pub const TAG_STUDY_DATE: Tag = Tag(0x0008, 0x0020);
pub const TAG_STUDY_TIME: Tag = Tag(0x0008, 0x0030);
pub const TAG_ACCESSION_NUMBER: Tag = Tag(0x0008, 0x0050);
pub const TAG_MODALITIES_IN_STUDY: Tag = Tag(0x0008, 0x0061);
pub const TAG_STUDY_DESCRIPTION: Tag = Tag(0x0008, 0x1030);
pub const TAG_STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);
pub const TAG_STUDY_ID: Tag = Tag(0x0020, 0x0010);
pub const TAG_NUM_STUDY_SERIES: Tag = Tag(0x0020, 0x1206);
pub const TAG_NUM_STUDY_INSTANCES: Tag = Tag(0x0020, 0x1208);

// Series
pub const TAG_SERIES_DATE: Tag = Tag(0x0008, 0x0021);
pub const TAG_SERIES_TIME: Tag = Tag(0x0008, 0x0031);
pub const TAG_MODALITY: Tag = Tag(0x0008, 0x0060);
pub const TAG_SERIES_DESCRIPTION: Tag = Tag(0x0008, 0x103E);
pub const TAG_SERIES_INSTANCE_UID: Tag = Tag(0x0020, 0x000E);
pub const TAG_SERIES_NUMBER: Tag = Tag(0x0020, 0x0011);
pub const TAG_NUM_SERIES_INSTANCES: Tag = Tag(0x0020, 0x1209);

// Instance
pub const TAG_SOP_CLASS_UID: Tag = Tag(0x0008, 0x0016);
pub const TAG_SOP_INSTANCE_UID: Tag = Tag(0x0008, 0x0018);
pub const TAG_INSTANCE_NUMBER: Tag = Tag(0x0020, 0x0013);
#[allow(dead_code)]
pub const TAG_ROWS: Tag = Tag(0x0028, 0x0010);
#[allow(dead_code)]
pub const TAG_COLUMNS: Tag = Tag(0x0028, 0x0011);

// ── Tag → QIDO keyword name ───────────────────────────────────────────────────

/// Return the QIDO-RS keyword name for a tag, if it is a filterable attribute.
fn qido_keyword(tag: Tag) -> Option<&'static str> {
    match tag {
        TAG_PATIENT_NAME => Some("PatientName"),
        TAG_PATIENT_ID => Some("PatientID"),
        TAG_PATIENT_BIRTH_DATE => Some("PatientBirthDate"),
        TAG_PATIENT_SEX => Some("PatientSex"),
        TAG_STUDY_DATE => Some("StudyDate"),
        TAG_STUDY_TIME => Some("StudyTime"),
        TAG_ACCESSION_NUMBER => Some("AccessionNumber"),
        TAG_MODALITIES_IN_STUDY => Some("ModalitiesInStudy"),
        TAG_STUDY_DESCRIPTION => Some("StudyDescription"),
        TAG_STUDY_INSTANCE_UID => Some("StudyInstanceUID"),
        TAG_STUDY_ID => Some("StudyID"),
        TAG_MODALITY => Some("Modality"),
        TAG_SERIES_DESCRIPTION => Some("SeriesDescription"),
        TAG_SERIES_INSTANCE_UID => Some("SeriesInstanceUID"),
        TAG_SERIES_NUMBER => Some("SeriesNumber"),
        TAG_SOP_INSTANCE_UID => Some("SOPInstanceUID"),
        TAG_SOP_CLASS_UID => Some("SOPClassUID"),
        TAG_INSTANCE_NUMBER => Some("InstanceNumber"),
        _ => None,
    }
}

/// Return `true` if a C-FIND attribute value should be used as a QIDO filter.
/// Empty strings and bare wildcards are "requesting the attribute" without filtering.
fn is_filter_value(value: &str) -> bool {
    let v = value.trim();
    !v.is_empty() && v != "*"
}

// ── C-FIND identifier → QIDO query parameters ─────────────────────────────────

/// Extract QIDO-RS query parameters from a C-FIND identifier dataset.
///
/// Returns a [`HashMap<String, String>`] suitable for use as URL query params.
pub fn cfind_to_qido_params(identifier: &InMemDicomObject) -> HashMap<String, String> {
    let mut params = HashMap::new();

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

    for tag in &tags_to_check {
        let Some(keyword) = qido_keyword(*tag) else {
            continue;
        };
        let Ok(elem) = identifier.element(*tag) else {
            continue;
        };
        let Ok(value) = elem.value().to_str() else {
            continue;
        };
        if is_filter_value(&value) {
            params.insert(keyword.to_string(), value.trim().to_string());
        }
    }

    params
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
