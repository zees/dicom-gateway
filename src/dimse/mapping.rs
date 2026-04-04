//! Maps C-FIND identifier attributes ↔ QIDO-RS query parameters.

use anyhow::Result;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;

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
//pub const TAG_NUM_STUDY_SERIES: Tag = Tag(0x0020, 0x1206);
//pub const TAG_NUM_STUDY_INSTANCES: Tag = Tag(0x0020, 0x1208);

// Series
//pub const TAG_SERIES_DATE: Tag = Tag(0x0008, 0x0021);
//pub const TAG_SERIES_TIME: Tag = Tag(0x0008, 0x0031);
pub const TAG_MODALITY: Tag = Tag(0x0008, 0x0060);
pub const TAG_SERIES_DESCRIPTION: Tag = Tag(0x0008, 0x103E);
pub const TAG_SERIES_INSTANCE_UID: Tag = Tag(0x0020, 0x000E);
pub const TAG_SERIES_NUMBER: Tag = Tag(0x0020, 0x0011);
//pub const TAG_NUM_SERIES_INSTANCES: Tag = Tag(0x0020, 0x1209);

// Instance
pub const TAG_SOP_CLASS_UID: Tag = Tag(0x0008, 0x0016);
pub const TAG_SOP_INSTANCE_UID: Tag = Tag(0x0008, 0x0018);
pub const TAG_CONTENT_DATE: Tag = Tag(0x0008, 0x0023);
pub const TAG_CONTENT_TIME: Tag = Tag(0x0008, 0x0033);
pub const TAG_INSTANCE_NUMBER: Tag = Tag(0x0020, 0x0013);
pub const TAG_IMAGE_POSITION_PATIENT: Tag = Tag(0x0020, 0x0032);
pub const TAG_ROWS: Tag = Tag(0x0028, 0x0010);
pub const TAG_COLUMNS: Tag = Tag(0x0028, 0x0011);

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
/// Returns `(Tag, value)` pairs for use with [`dicom_web::QidoRequest::with_filter`].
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
