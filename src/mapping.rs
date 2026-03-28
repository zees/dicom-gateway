//! Maps C-FIND identifier attributes ↔ QIDO-RS query parameters.

use anyhow::Result;
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use serde_json::Value;
use std::collections::HashMap;
use tracing::warn;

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

// ── QIDO JSON match → C-FIND response dataset ─────────────────────────────────

/// Encode a DICOMweb tag address (e.g. `"00100020"`) as a hex string.
fn tag_key(group: u16, element: u16) -> String {
    format!("{:04X}{:04X}", group, element)
}

/// Extract the first string value from a DICOMweb attribute node.
///
/// Handles plain strings, numbers, and the PersonName object format.
fn dicomweb_first_string(attr: &Value) -> Option<String> {
    let values = attr.get("Value")?.as_array()?;
    if values.is_empty() {
        return None;
    }
    let v = &values[0];
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Object(obj) => {
            // PersonName: {"Alphabetic": "Doe^John", ...}
            obj.get("Alphabetic")
                .and_then(|a| a.as_str())
                .map(|s| s.to_string())
        }
        _ => None,
    }
}

/// Extract all string values (multi-value) from a DICOMweb attribute node.
fn dicomweb_strings(attr: &Value) -> Vec<String> {
    let Some(values) = attr.get("Value").and_then(|v| v.as_array()) else {
        return vec![];
    };
    values
        .iter()
        .filter_map(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Object(o) => o
                .get("Alphabetic")
                .and_then(|a| a.as_str())
                .map(|s| s.to_string()),
            _ => None,
        })
        .collect()
}

/// Put a string element into a DICOM object, skipping empty values.
fn put_string(obj: &mut InMemDicomObject, tag: Tag, vr: VR, value: &str) {
    if value.is_empty() {
        return;
    }
    // PrimitiveValue::Strs is the correct variant for multi-value string VRs
    // (CS, LO, PN, SH, DA, DT, TM, UI, IS, …).
    obj.put(DataElement::new(
        tag,
        vr,
        PrimitiveValue::Strs(vec![value.to_string()].into()),
    ));
}

/// Put a multi-value string element (e.g. CS with multiple values).
fn put_strings(obj: &mut InMemDicomObject, tag: Tag, vr: VR, values: Vec<String>) {
    if values.is_empty() {
        return;
    }
    obj.put(DataElement::new(tag, vr, PrimitiveValue::Strs(values.into())));
}

/// Convert a single DICOMweb JSON match object into a C-FIND response dataset.
///
/// `query_level` is one of `"STUDY"`, `"SERIES"`, or `"IMAGE"`.
pub fn qido_match_to_cfind_dataset(
    match_json: &Value,
    query_level: &str,
) -> Result<InMemDicomObject> {
    let mut obj = InMemDicomObject::new_empty();

    // QueryRetrieveLevel – always present
    obj.put(DataElement::new(
        TAG_QUERY_RETRIEVE_LEVEL,
        VR::CS,
        PrimitiveValue::Str(query_level.to_string()),
    ));

    /// Helper: get the JSON attribute node for a DICOM tag.
    macro_rules! attr {
        ($group:literal, $element:literal) => {
            match_json.get(&tag_key($group, $element))
        };
    }

    // ── Patient attributes ────────────────────────────────────────────────────
    if let Some(a) = attr!(0x0010, 0x0010) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_PATIENT_NAME, VR::PN, &v);
        }
    }
    if let Some(a) = attr!(0x0010, 0x0020) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_PATIENT_ID, VR::LO, &v);
        }
    }
    if let Some(a) = attr!(0x0010, 0x0030) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_PATIENT_BIRTH_DATE, VR::DA, &v);
        }
    }
    if let Some(a) = attr!(0x0010, 0x0040) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_PATIENT_SEX, VR::CS, &v);
        }
    }

    // ── Study attributes ──────────────────────────────────────────────────────
    if let Some(a) = attr!(0x0008, 0x0020) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_STUDY_DATE, VR::DA, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0030) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_STUDY_TIME, VR::TM, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0050) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_ACCESSION_NUMBER, VR::SH, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0061) {
        let vals = dicomweb_strings(a);
        put_strings(&mut obj, TAG_MODALITIES_IN_STUDY, VR::CS, vals);
    }
    if let Some(a) = attr!(0x0008, 0x1030) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_STUDY_DESCRIPTION, VR::LO, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x000D) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_STUDY_INSTANCE_UID, VR::UI, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x0010) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_STUDY_ID, VR::SH, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x1206) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_NUM_STUDY_SERIES, VR::IS, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x1208) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_NUM_STUDY_INSTANCES, VR::IS, &v);
        }
    }

    // ── Series attributes ─────────────────────────────────────────────────────
    if let Some(a) = attr!(0x0008, 0x0021) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SERIES_DATE, VR::DA, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0031) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SERIES_TIME, VR::TM, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0060) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_MODALITY, VR::CS, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x103E) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SERIES_DESCRIPTION, VR::LO, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x000E) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SERIES_INSTANCE_UID, VR::UI, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x0011) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SERIES_NUMBER, VR::IS, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x1209) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_NUM_SERIES_INSTANCES, VR::IS, &v);
        }
    }

    // ── Instance attributes ───────────────────────────────────────────────────
    if let Some(a) = attr!(0x0008, 0x0016) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SOP_CLASS_UID, VR::UI, &v);
        }
    }
    if let Some(a) = attr!(0x0008, 0x0018) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_SOP_INSTANCE_UID, VR::UI, &v);
        }
    }
    if let Some(a) = attr!(0x0020, 0x0013) {
        if let Some(v) = dicomweb_first_string(a) {
            put_string(&mut obj, TAG_INSTANCE_NUMBER, VR::IS, &v);
        }
    }

    // Log any attributes in the JSON that we didn't map
    if let Some(obj_map) = match_json.as_object() {
        for key in obj_map.keys() {
            if key.len() == 8 {
                // Check if we know this tag by trying to parse it
                let group = u16::from_str_radix(&key[0..4], 16).unwrap_or(0);
                let element = u16::from_str_radix(&key[4..8], 16).unwrap_or(0);
                let tag = Tag(group, element);
                // Only warn for non-trivial tags not already mapped above
                if qido_keyword(tag).is_none()
                    && group != 0x0008
                    && group != 0x0010
                    && group != 0x0020
                    && group != 0x0028
                {
                    warn!(tag = key, "Unmapped DICOMweb attribute in response");
                }
            }
        }
    }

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
