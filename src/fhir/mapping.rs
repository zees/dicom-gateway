/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
//! DICOM archive rows → FHIR R4 Patient / ImagingStudy resources.

use crate::archive::store::{InstanceRow, SeriesRow, StudyRow};
use super::types::{
    Coding, HumanName, Identifier, ImagingStudy, ImagingStudyInstance, ImagingStudySeries,
    Patient, Reference,
};

// ── Patient ID / study ID helpers ─────────────────────────────────────────────

/// Derive a FHIR-safe resource ID from a DICOM Patient ID.
///
/// FHIR IDs allow `[A-Za-z0-9\-\.]` up to 64 characters. Characters
/// outside that set are replaced with `-`.
pub fn patient_fhir_id(patient_id: Option<&str>) -> String {
    let pid = patient_id.unwrap_or("unknown");
    let sanitized: String = pid
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    if sanitized.is_empty() || sanitized.chars().all(|c| c == '-') {
        "unknown".into()
    } else {
        sanitized
    }
}

/// Use the Study Instance UID directly as the FHIR resource ID.
/// DICOM UIDs contain only digits and dots, both valid in FHIR IDs.
pub fn study_fhir_id(study_uid: &str) -> &str {
    study_uid
}

// ── Patient mapping ───────────────────────────────────────────────────────────

pub fn study_row_to_patient(row: &StudyRow) -> Patient {
    let id = patient_fhir_id(row.patient_id.as_deref());
    let mut patient = Patient::new(id);

    if let Some(pid) = &row.patient_id {
        patient.identifier.push(Identifier {
            system: Some("urn:dicom:patient-id".into()),
            value: Some(pid.clone()),
        });
    }

    if let Some(pn) = &row.patient_name {
        if let Some(name) = parse_dicom_name(pn) {
            patient.name.push(name);
        }
    }

    if let Some(dob) = &row.patient_birth_date {
        patient.birth_date = parse_dicom_date(dob);
    }

    if let Some(sex) = &row.patient_sex {
        patient.gender = Some(map_dicom_sex(sex));
    }

    patient
}

// ── ImagingStudy mapping ──────────────────────────────────────────────────────

pub fn study_row_to_imaging_study(
    row: &StudyRow,
    series: Vec<ImagingStudySeries>,
    endpoint_url: Option<&str>,
) -> ImagingStudy {
    let id = study_fhir_id(&row.study_instance_uid).to_string();
    let patient_id = patient_fhir_id(row.patient_id.as_deref());
    let mut study = ImagingStudy::new(&id, &patient_id);

    study.identifier.push(Identifier {
        system: Some("urn:dicom:uid".into()),
        value: Some(format!("urn:oid:{}", row.study_instance_uid)),
    });

    study.started = row.study_date.as_deref().and_then(parse_dicom_date).map(|date| {
        match row.study_time.as_deref().and_then(parse_dicom_time) {
            Some(time) => format!("{date}T{time}"),
            None => date,
        }
    });

    if let Some(url) = endpoint_url {
        study.endpoint.push(Reference { reference: Some(url.to_string()) });
    }

    let n_series = series.len() as u32;
    let n_instances: u32 = series.iter().filter_map(|s| s.number_of_instances).sum();
    study.number_of_series = Some(n_series);
    study.number_of_instances = if n_instances > 0 { Some(n_instances) } else { None };
    study.series = series;

    study
}

pub fn series_row_to_imaging_series(
    row: &SeriesRow,
    instances: Vec<ImagingStudyInstance>,
) -> ImagingStudySeries {
    let n = instances.len() as u32;
    ImagingStudySeries {
        uid: row.series_instance_uid.clone(),
        modality: Coding {
            system: Some("http://dicom.nema.org/resources/ontology/DCM".into()),
            code: row.modality.clone().unwrap_or_default(),
            display: None,
        },
        number: row.series_number.clone(),
        description: row.series_description.clone(),
        number_of_instances: Some(n),
        instance: instances,
    }
}

/// Build a series summary without loading individual instances (for search results).
pub fn series_row_to_summary(row: &SeriesRow) -> ImagingStudySeries {
    ImagingStudySeries {
        uid: row.series_instance_uid.clone(),
        modality: Coding {
            system: Some("http://dicom.nema.org/resources/ontology/DCM".into()),
            code: row.modality.clone().unwrap_or_default(),
            display: None,
        },
        number: row.series_number.clone(),
        description: row.series_description.clone(),
        // Instance count not loaded in search results
        number_of_instances: None,
        instance: vec![],
    }
}

pub fn instance_row_to_imaging_instance(row: &InstanceRow) -> ImagingStudyInstance {
    ImagingStudyInstance {
        uid: row.sop_instance_uid.clone(),
        sop_class: Coding {
            // urn:ietf:rfc:3986 is the FHIR system for OID URNs
            system: Some("urn:ietf:rfc:3986".into()),
            code: format!("urn:oid:{}", row.sop_class_uid),
            display: None,
        },
        number: row.instance_number.clone(),
    }
}

// ── DICOM format helpers ──────────────────────────────────────────────────────

/// Parse a DICOM PN value (`Family^Given^Middle^Prefix^Suffix`) into a FHIR HumanName.
fn parse_dicom_name(pn: &str) -> Option<HumanName> {
    // Only use the alphabetic component (ignore ideographic / phonetic components separated by '=')
    let alphabetic = pn.split('=').next().unwrap_or(pn);
    let parts: Vec<&str> = alphabetic.split('^').collect();

    let family = parts.first().map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let given_name = parts.get(1).map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let middle_name = parts.get(2).map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let prefix = parts.get(3).map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);
    let suffix = parts.get(4).map(|s| s.trim()).filter(|s| !s.is_empty()).map(str::to_string);

    if family.is_none() && given_name.is_none() {
        return None;
    }

    let mut given = Vec::new();
    if let Some(g) = given_name { given.push(g); }
    if let Some(m) = middle_name { given.push(m); }

    Some(HumanName {
        family,
        given,
        prefix: prefix.into_iter().collect(),
        suffix: suffix.into_iter().collect(),
    })
}

/// Convert a DICOM DA value (`YYYYMMDD`) to a FHIR date string (`YYYY-MM-DD`).
fn parse_dicom_date(da: &str) -> Option<String> {
    let d = da.trim();
    if d.len() == 8 && d.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{}-{}-{}", &d[..4], &d[4..6], &d[6..8]))
    } else {
        None
    }
}

/// Convert a DICOM TM value (`HHmmss[.ffffff]`) to an ISO 8601 time string (`HH:mm:ss`).
fn parse_dicom_time(tm: &str) -> Option<String> {
    let t = tm.trim().split('.').next().unwrap_or(tm.trim());
    if t.len() >= 6 && t.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{}:{}:{}", &t[..2], &t[2..4], &t[4..6]))
    } else if t.len() >= 4 && t.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{}:{}:00", &t[..2], &t[2..4]))
    } else if t.len() >= 2 && t.chars().all(|c| c.is_ascii_digit()) {
        Some(format!("{}:00:00", &t[..2]))
    } else {
        None
    }
}

/// Map a DICOM sex code (`M`, `F`, `O`) to a FHIR gender string.
fn map_dicom_sex(sex: &str) -> String {
    match sex.trim() {
        "M" | "m" => "male".into(),
        "F" | "f" => "female".into(),
        "O" | "o" => "other".into(),
        _ => "unknown".into(),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patient_id_sanitisation() {
        assert_eq!(patient_fhir_id(Some("PAT001")), "PAT001");
        assert_eq!(patient_fhir_id(Some("P AT 1")), "P-AT-1");
        assert_eq!(patient_fhir_id(None), "unknown");
        assert_eq!(patient_fhir_id(Some("")), "unknown");
    }

    #[test]
    fn dicom_name_alphabetic_only() {
        let name = parse_dicom_name("Müller^Hans^Dr").unwrap();
        assert_eq!(name.family.as_deref(), Some("Müller"));
        assert_eq!(name.given, vec!["Hans", "Dr"]);
    }

    #[test]
    fn dicom_name_with_prefix() {
        let name = parse_dicom_name("Smith^John^^Prof").unwrap();
        assert_eq!(name.family.as_deref(), Some("Smith"));
        assert_eq!(name.given, vec!["John"]);
        assert_eq!(name.prefix, vec!["Prof"]);
    }

    #[test]
    fn dicom_name_ignores_ideographic_component() {
        let name = parse_dicom_name("Yamada^Tarou=山田^太郎=やまだ^たろう").unwrap();
        assert_eq!(name.family.as_deref(), Some("Yamada"));
        assert_eq!(name.given, vec!["Tarou"]);
    }

    #[test]
    fn dicom_date_conversion() {
        assert_eq!(parse_dicom_date("20231215"), Some("2023-12-15".into()));
        assert_eq!(parse_dicom_date(""), None);
        assert_eq!(parse_dicom_date("2023121"), None);
    }

    #[test]
    fn dicom_time_conversion() {
        assert_eq!(parse_dicom_time("143022"), Some("14:30:22".into()));
        assert_eq!(parse_dicom_time("143022.123456"), Some("14:30:22".into()));
        assert_eq!(parse_dicom_time("1430"), Some("14:30:00".into()));
    }

    #[test]
    fn dicom_sex_mapping() {
        assert_eq!(map_dicom_sex("M"), "male");
        assert_eq!(map_dicom_sex("F"), "female");
        assert_eq!(map_dicom_sex("O"), "other");
        assert_eq!(map_dicom_sex("X"), "unknown");
    }
}
