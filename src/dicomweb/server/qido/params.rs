//! QIDO-RS HTTP query parameter structs and their mapping to DIMSE C-FIND
//! identifier datasets (Implicit VR LE encoded).

use serde::Deserialize;

use crate::dimse::scu::{
    cfind::{instance_return_attrs, series_return_attrs, study_return_attrs},
    encode::{encode_empty, encode_identifier_dataset, encode_str, encode_uid},
};

// ─── Query parameter structs ──────────────────────────────────────────────────

/// `GET /studies?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StudyQueryParams {
    #[serde(rename = "StudyDate")]
    pub study_date: Option<String>,
    #[serde(rename = "StudyTime")]
    pub study_time: Option<String>,
    #[serde(rename = "AccessionNumber")]
    pub accession_number: Option<String>,
    #[serde(rename = "ModalitiesInStudy")]
    pub modalities_in_study: Option<String>,
    #[serde(rename = "ReferringPhysicianName")]
    pub referring_physician_name: Option<String>,
    #[serde(rename = "PatientName")]
    pub patient_name: Option<String>,
    #[serde(rename = "PatientID")]
    pub patient_id: Option<String>,
    #[serde(rename = "StudyInstanceUID")]
    pub study_instance_uid: Option<String>,
    #[serde(rename = "StudyID")]
    pub study_id: Option<String>,
    #[serde(rename = "StudyDescription")]
    pub study_description: Option<String>,
}

/// `GET /studies/{studyUID}/series?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SeriesQueryParams {
    #[serde(rename = "Modality")]
    pub modality: Option<String>,
    #[serde(rename = "SeriesInstanceUID")]
    pub series_instance_uid: Option<String>,
    #[serde(rename = "SeriesNumber")]
    pub series_number: Option<String>,
    #[serde(rename = "SeriesDescription")]
    pub series_description: Option<String>,
    #[serde(rename = "PerformedProcedureStepStartDate")]
    pub performed_procedure_step_start_date: Option<String>,
}

/// `GET /studies/{studyUID}/series/{seriesUID}/instances?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InstanceQueryParams {
    #[serde(rename = "SOPClassUID")]
    pub sop_class_uid: Option<String>,
    #[serde(rename = "SOPInstanceUID")]
    pub sop_instance_uid: Option<String>,
    #[serde(rename = "InstanceNumber")]
    pub instance_number: Option<String>,
}

// ─── Identifier builders ──────────────────────────────────────────────────────

pub fn build_study_identifier(params: &StudyQueryParams) -> Vec<u8> {
    let mut elements: Vec<(u16, u16, Vec<u8>)> = Vec::new();

    elements.push((0x0008, 0x0052, encode_str("STUDY")));

    push_str(&mut elements, 0x0008, 0x0020, params.study_date.as_deref());
    push_str(&mut elements, 0x0008, 0x0030, params.study_time.as_deref());
    push_str(&mut elements, 0x0008, 0x0050, params.accession_number.as_deref());
    push_str(&mut elements, 0x0008, 0x0090, params.referring_physician_name.as_deref());
    push_str(&mut elements, 0x0008, 0x1030, params.study_description.as_deref());
    push_str(&mut elements, 0x0008, 0x0061, params.modalities_in_study.as_deref());
    push_str(&mut elements, 0x0010, 0x0010, params.patient_name.as_deref());
    push_str(&mut elements, 0x0010, 0x0020, params.patient_id.as_deref());
    push_uid(&mut elements, 0x0020, 0x000D, params.study_instance_uid.as_deref());
    push_str(&mut elements, 0x0020, 0x0010, params.study_id.as_deref());

    elements.extend(study_return_attrs());

    encode_identifier_dataset(&elements)
}

pub fn build_series_identifier(study_uid: &str, params: &SeriesQueryParams) -> Vec<u8> {
    let mut elements: Vec<(u16, u16, Vec<u8>)> = Vec::new();

    elements.push((0x0008, 0x0052, encode_str("SERIES")));
    elements.push((0x0020, 0x000D, encode_uid(study_uid)));

    push_str(&mut elements, 0x0008, 0x0060, params.modality.as_deref());
    push_str(&mut elements, 0x0008, 0x103E, params.series_description.as_deref());
    push_uid(&mut elements, 0x0020, 0x000E, params.series_instance_uid.as_deref());
    push_str(&mut elements, 0x0020, 0x0011, params.series_number.as_deref());
    push_str(&mut elements, 0x0040, 0x0244, params.performed_procedure_step_start_date.as_deref());

    elements.extend(series_return_attrs());

    elements.push((0x0008, 0x0050, encode_empty())); // AccessionNumber
    elements.push((0x0010, 0x0010, encode_empty())); // PatientName
    elements.push((0x0010, 0x0020, encode_empty())); // PatientID

    encode_identifier_dataset(&elements)
}

pub fn build_instance_identifier(
    study_uid: &str,
    series_uid: &str,
    params: &InstanceQueryParams,
) -> Vec<u8> {
    let mut elements: Vec<(u16, u16, Vec<u8>)> = Vec::new();

    elements.push((0x0008, 0x0052, encode_str("IMAGE")));
    elements.push((0x0020, 0x000D, encode_uid(study_uid)));
    elements.push((0x0020, 0x000E, encode_uid(series_uid)));

    push_uid(&mut elements, 0x0008, 0x0016, params.sop_class_uid.as_deref());
    push_uid(&mut elements, 0x0008, 0x0018, params.sop_instance_uid.as_deref());
    push_str(&mut elements, 0x0020, 0x0013, params.instance_number.as_deref());

    elements.extend(instance_return_attrs());

    encode_identifier_dataset(&elements)
}

// ─── Private helpers ──────────────────────────────────────────────────────────

fn push_str(out: &mut Vec<(u16, u16, Vec<u8>)>, g: u16, e: u16, value: Option<&str>) {
    out.push((g, e, match value {
        Some(v) => encode_str(v),
        None    => encode_empty(),
    }));
}

fn push_uid(out: &mut Vec<(u16, u16, Vec<u8>)>, g: u16, e: u16, value: Option<&str>) {
    out.push((g, e, match value {
        Some(v) => encode_uid(v),
        None    => encode_empty(),
    }));
}
