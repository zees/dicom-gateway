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
    #[serde(rename = "SeriesDate")]
    pub series_date: Option<String>,
    #[serde(rename = "SeriesTime")]
    pub series_time: Option<String>,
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

    push_charset_if_non_ascii(&mut elements, &[
        params.patient_name.as_deref(),
        params.patient_id.as_deref(),
        params.accession_number.as_deref(),
        params.referring_physician_name.as_deref(),
        params.study_description.as_deref(),
        params.study_id.as_deref(),
    ]);

    encode_identifier_dataset(&elements)
}

pub fn build_series_identifier(study_uid: &str, params: &SeriesQueryParams) -> Vec<u8> {
    let mut elements: Vec<(u16, u16, Vec<u8>)> = Vec::new();

    elements.push((0x0008, 0x0052, encode_str("SERIES")));
    elements.push((0x0020, 0x000D, encode_uid(study_uid)));

    push_str(&mut elements, 0x0008, 0x0021, params.series_date.as_deref());
    push_str(&mut elements, 0x0008, 0x0031, params.series_time.as_deref());
    push_str(&mut elements, 0x0008, 0x0060, params.modality.as_deref());
    push_str(&mut elements, 0x0008, 0x103E, params.series_description.as_deref());
    push_uid(&mut elements, 0x0020, 0x000E, params.series_instance_uid.as_deref());
    push_str(&mut elements, 0x0020, 0x0011, params.series_number.as_deref());
    push_str(&mut elements, 0x0040, 0x0244, params.performed_procedure_step_start_date.as_deref());

    elements.extend(series_return_attrs());

    elements.push((0x0008, 0x0050, encode_empty())); // AccessionNumber
    elements.push((0x0010, 0x0010, encode_empty())); // PatientName
    elements.push((0x0010, 0x0020, encode_empty())); // PatientID

    push_charset_if_non_ascii(&mut elements, &[
        params.series_description.as_deref(),
    ]);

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

/// QIDO query values arrive as UTF-8 (percent-decoded HTTP params) and are
/// written verbatim by `encode_str`. If any is non-ASCII, the identifier must
/// declare UTF-8 via SpecificCharacterSet (0008,0005) so the C-FIND decoder
/// interprets those bytes correctly; it sorts to the front of the dataset.
fn push_charset_if_non_ascii(out: &mut Vec<(u16, u16, Vec<u8>)>, values: &[Option<&str>]) {
    if values.iter().flatten().any(|v| !v.is_ascii()) {
        out.push((0x0008, 0x0005, encode_str("ISO_IR 192")));
    }
}

fn push_uid(out: &mut Vec<(u16, u16, Vec<u8>)>, g: u16, e: u16, value: Option<&str>) {
    out.push((g, e, match value {
        Some(v) => encode_uid(v),
        None    => encode_empty(),
    }));
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use dicom_core::Tag;
    use dicom_object::InMemDicomObject;
    use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

    use super::*;

    fn decode(bytes: &[u8]) -> InMemDicomObject {
        InMemDicomObject::read_dataset_with_ts(
            Cursor::new(bytes),
            &IMPLICIT_VR_LITTLE_ENDIAN.erased(),
        )
        .unwrap()
    }

    fn tag_str(obj: &InMemDicomObject, tag: Tag) -> String {
        obj.element(tag)
            .unwrap()
            .value()
            .to_str()
            .unwrap()
            .trim()
            .trim_end_matches('\0')
            .to_string()
    }

    #[test]
    fn study_identifier_query_level_is_study() {
        let bytes = build_study_identifier(&StudyQueryParams::default());
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0052)), "STUDY");
    }

    #[test]
    fn study_identifier_patient_id_param_sets_tag() {
        let params = StudyQueryParams {
            patient_id: Some("P001".to_string()),
            ..Default::default()
        };
        let bytes = build_study_identifier(&params);
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0010, 0x0020)), "P001");
    }

    #[test]
    fn study_identifier_study_date_param_sets_tag() {
        let params = StudyQueryParams {
            study_date: Some("20240101".to_string()),
            ..Default::default()
        };
        let bytes = build_study_identifier(&params);
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0020)), "20240101");
    }

    #[test]
    fn series_identifier_query_level_is_series() {
        let bytes = build_series_identifier("1.2.3", &SeriesQueryParams::default());
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0052)), "SERIES");
    }

    #[test]
    fn series_identifier_includes_study_uid() {
        let bytes = build_series_identifier("1.2.3", &SeriesQueryParams::default());
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0020, 0x000D)), "1.2.3");
    }

    #[test]
    fn series_identifier_modality_param_sets_tag() {
        let params = SeriesQueryParams {
            modality: Some("CT".to_string()),
            ..Default::default()
        };
        let bytes = build_series_identifier("1.2.3", &params);
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0060)), "CT");
    }

    #[test]
    fn study_identifier_declares_utf8_for_non_ascii_name() {
        let params = StudyQueryParams {
            patient_name: Some("Müller".to_string()),
            ..Default::default()
        };
        let obj = decode(&build_study_identifier(&params));
        assert_eq!(tag_str(&obj, Tag(0x0008, 0x0005)), "ISO_IR 192");
        // And the name decodes back intact via the declared charset.
        assert_eq!(tag_str(&obj, Tag(0x0010, 0x0010)), "Müller");
    }

    #[test]
    fn study_identifier_ascii_name_omits_charset() {
        let params = StudyQueryParams {
            patient_name: Some("SMITH".to_string()),
            ..Default::default()
        };
        let obj = decode(&build_study_identifier(&params));
        assert!(obj.element(Tag(0x0008, 0x0005)).is_err());
    }

    #[test]
    fn series_identifier_series_date_param_sets_tag() {
        let params = SeriesQueryParams {
            series_date: Some("20240315".to_string()),
            ..Default::default()
        };
        let bytes = build_series_identifier("1.2.3", &params);
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0021)), "20240315");
    }

    #[test]
    fn series_identifier_requests_series_date_time_as_return_keys() {
        // With no SeriesDate/SeriesTime filter, the tags must still be present
        // (empty) so QIDO responses carry them back.
        let bytes = build_series_identifier("1.2.3", &SeriesQueryParams::default());
        let obj = decode(&bytes);
        assert!(obj.element(Tag(0x0008, 0x0021)).is_ok(), "SeriesDate return key missing");
        assert!(obj.element(Tag(0x0008, 0x0031)).is_ok(), "SeriesTime return key missing");
    }

    #[test]
    fn instance_identifier_query_level_is_image() {
        let bytes =
            build_instance_identifier("1.2.3", "1.2.3.4", &InstanceQueryParams::default());
        assert_eq!(tag_str(&decode(&bytes), Tag(0x0008, 0x0052)), "IMAGE");
    }

    #[test]
    fn instance_identifier_includes_study_and_series_uid() {
        let bytes =
            build_instance_identifier("1.2.3", "1.2.3.4", &InstanceQueryParams::default());
        let obj = decode(&bytes);
        assert_eq!(tag_str(&obj, Tag(0x0020, 0x000D)), "1.2.3");
        assert_eq!(tag_str(&obj, Tag(0x0020, 0x000E)), "1.2.3.4");
    }

    #[test]
    fn instance_identifier_sop_class_param_sets_tag() {
        let params = InstanceQueryParams {
            sop_class_uid: Some("1.2.840.10008.5.1.4.1.1.2".to_string()),
            ..Default::default()
        };
        let bytes = build_instance_identifier("1.2.3", "1.2.3.4", &params);
        assert_eq!(
            tag_str(&decode(&bytes), Tag(0x0008, 0x0016)),
            "1.2.840.10008.5.1.4.1.1.2"
        );
    }
}
