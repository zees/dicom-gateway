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
//
// PS3.18 §8.3.4 names a matching attribute either by keyword or by its tag as
// eight hex digits, so every field answers to both. Without the tag alias the
// parameter is silently ignored and the query matches everything — which is
// exactly what this gateway's own QIDO-RS client, sending tags, ran into.

/// `GET /studies?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StudyQueryParams {
    #[serde(rename = "StudyDate", alias = "00080020")]
    pub study_date: Option<String>,
    #[serde(rename = "StudyTime", alias = "00080030")]
    pub study_time: Option<String>,
    #[serde(rename = "AccessionNumber", alias = "00080050")]
    pub accession_number: Option<String>,
    #[serde(rename = "ModalitiesInStudy", alias = "00080061")]
    pub modalities_in_study: Option<String>,
    #[serde(rename = "ReferringPhysicianName", alias = "00080090")]
    pub referring_physician_name: Option<String>,
    #[serde(rename = "PatientName", alias = "00100010")]
    pub patient_name: Option<String>,
    #[serde(rename = "PatientID", alias = "00100020")]
    pub patient_id: Option<String>,
    #[serde(rename = "StudyInstanceUID", alias = "0020000D", alias = "0020000d")]
    pub study_instance_uid: Option<String>,
    #[serde(rename = "StudyID", alias = "00200010")]
    pub study_id: Option<String>,
    #[serde(rename = "StudyDescription", alias = "00081030")]
    pub study_description: Option<String>,
    #[serde(rename = "limit")]
    pub limit: Option<usize>,
    #[serde(rename = "offset")]
    pub offset: Option<usize>,
}

/// `GET /studies/{studyUID}/series?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SeriesQueryParams {
    #[serde(rename = "Modality", alias = "00080060")]
    pub modality: Option<String>,
    #[serde(rename = "SeriesInstanceUID", alias = "0020000E", alias = "0020000e")]
    pub series_instance_uid: Option<String>,
    #[serde(rename = "SeriesNumber", alias = "00200011")]
    pub series_number: Option<String>,
    #[serde(rename = "SeriesDescription", alias = "0008103E", alias = "0008103e")]
    pub series_description: Option<String>,
    #[serde(rename = "SeriesDate", alias = "00080021")]
    pub series_date: Option<String>,
    #[serde(rename = "SeriesTime", alias = "00080031")]
    pub series_time: Option<String>,
    #[serde(rename = "PerformedProcedureStepStartDate", alias = "00400244")]
    pub performed_procedure_step_start_date: Option<String>,
    #[serde(rename = "limit")]
    pub limit: Option<usize>,
    #[serde(rename = "offset")]
    pub offset: Option<usize>,
}

/// `GET /studies/{studyUID}/series/{seriesUID}/instances?…`
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InstanceQueryParams {
    #[serde(rename = "SOPClassUID", alias = "00080016")]
    pub sop_class_uid: Option<String>,
    #[serde(rename = "SOPInstanceUID", alias = "00080018")]
    pub sop_instance_uid: Option<String>,
    #[serde(rename = "InstanceNumber", alias = "00200013")]
    pub instance_number: Option<String>,
    #[serde(rename = "limit")]
    pub limit: Option<usize>,
    #[serde(rename = "offset")]
    pub offset: Option<usize>,
}

// ─── Paging (PS3.18 §8.3.4.4) ─────────────────────────────────────────────────

/// Which slice of the matches a search returns: `offset` skipped, then at most
/// `limit`. Neither is a matching key, so neither reaches the C-FIND
/// identifier; they are applied to the result list.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Page {
    pub limit: Option<usize>,
    pub offset: usize,
}

impl Page {
    pub fn new(limit: Option<usize>, offset: Option<usize>) -> Self {
        Self { limit, offset: offset.unwrap_or(0) }
    }

    /// Cut `items` to this page. `true` when matches beyond the page were
    /// dropped — the case PS3.18 answers with a Warning header.
    pub fn apply<T>(self, items: &mut Vec<T>) -> bool {
        let total = items.len();
        items.drain(..self.offset.min(total));
        match self.limit {
            Some(limit) if items.len() > limit => {
                items.truncate(limit);
                true
            }
            _ => false,
        }
    }
}

impl StudyQueryParams {
    pub fn page(&self) -> Page { Page::new(self.limit, self.offset) }
}

impl SeriesQueryParams {
    pub fn page(&self) -> Page { Page::new(self.limit, self.offset) }
}

impl InstanceQueryParams {
    pub fn page(&self) -> Page { Page::new(self.limit, self.offset) }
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

    /// Parse a query string the way the axum `Query` extractor does.
    fn parse<T: serde::de::DeserializeOwned>(query: &str) -> T {
        let uri: axum::http::Uri = format!("/x?{query}").parse().unwrap();
        axum::extract::Query::<T>::try_from_uri(&uri).unwrap().0
    }

    #[test]
    fn study_params_accept_keywords() {
        let p: StudyQueryParams = parse("StudyInstanceUID=1.2.3&PatientID=P1");
        assert_eq!(p.study_instance_uid.as_deref(), Some("1.2.3"));
        assert_eq!(p.patient_id.as_deref(), Some("P1"));
    }

    #[test]
    fn study_params_accept_hex_tags() {
        let p: StudyQueryParams =
            parse("0020000D=1.2.3&00100020=P_1&00080061=RTDOSE&00080020=20240101-");
        assert_eq!(p.study_instance_uid.as_deref(), Some("1.2.3"));
        assert_eq!(p.patient_id.as_deref(), Some("P_1"));
        assert_eq!(p.modalities_in_study.as_deref(), Some("RTDOSE"));
        assert_eq!(p.study_date.as_deref(), Some("20240101-"));
    }

    #[test]
    fn study_params_accept_lowercase_hex_tags() {
        let p: StudyQueryParams = parse("0020000d=1.2.3");
        assert_eq!(p.study_instance_uid.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn series_params_accept_hex_tags() {
        let p: SeriesQueryParams = parse("00080060=CT&0020000E=1.2.3.4&0008103e=Plan");
        assert_eq!(p.modality.as_deref(), Some("CT"));
        assert_eq!(p.series_instance_uid.as_deref(), Some("1.2.3.4"));
        assert_eq!(p.series_description.as_deref(), Some("Plan"));
    }

    #[test]
    fn instance_params_accept_hex_tags() {
        let p: InstanceQueryParams = parse("00080016=1.2.840.10008.5.1.4.1.1.2&00080018=9.9&00200013=7");
        assert_eq!(p.sop_class_uid.as_deref(), Some("1.2.840.10008.5.1.4.1.1.2"));
        assert_eq!(p.sop_instance_uid.as_deref(), Some("9.9"));
        assert_eq!(p.instance_number.as_deref(), Some("7"));
    }

    #[test]
    fn paging_params_parse_and_apply() {
        let p: StudyQueryParams = parse("PatientID=*1*&limit=2&offset=1");
        let mut items = vec![1, 2, 3, 4, 5];
        assert!(p.page().apply(&mut items), "matches beyond the page were dropped");
        assert_eq!(items, vec![2, 3]);
    }

    #[test]
    fn a_page_that_holds_every_match_is_not_truncated() {
        let mut items = vec![1, 2, 3];
        assert!(!Page::new(Some(3), None).apply(&mut items));
        assert_eq!(items, vec![1, 2, 3]);
        let mut items = vec![1, 2, 3];
        assert!(!Page::new(None, Some(5)).apply(&mut items));
        assert!(items.is_empty());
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
