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
//! Axum handlers for FHIR R4 Patient and ImagingStudy endpoints.

use std::{collections::HashMap, sync::Arc};

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;

use crate::{
    app_state::AppState,
    archive::store::{ArchiveStore, CfindFilters},
    backend::Backend,
};
use super::{
    mapping::{
        instance_row_to_imaging_instance, patient_fhir_id, series_row_to_imaging_series,
        series_row_to_summary, study_fhir_id, study_row_to_imaging_study, study_row_to_patient,
    },
    types::{Bundle, CapabilityStatement},
};

const FHIR_JSON_TYPE: &str = "application/fhir+json";

fn fhir_json<T: serde::Serialize>(value: T) -> Response {
    (
        [(header::CONTENT_TYPE, FHIR_JSON_TYPE)],
        Json(value),
    )
        .into_response()
}

fn fhir_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, FHIR_JSON_TYPE)], msg.into()).into_response()
}

/// Extract the ArchiveStore from AppState, returning 503 for non-archive backends.
#[allow(clippy::result_large_err)]
fn require_archive(state: &AppState) -> Result<Arc<ArchiveStore>, Response> {
    match state.backend.as_ref() {
        Backend::LocalArchive(store) => Ok(Arc::clone(store)),
        _ => Err(fhir_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "FHIR frontend requires backend.mode = \"archive\"",
        )),
    }
}

// ── CapabilityStatement ───────────────────────────────────────────────────────

pub async fn capability_statement(State(_): State<Arc<AppState>>) -> Response {
    fhir_json(CapabilityStatement::default())
}

// ── Patient ───────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct PatientSearchParams {
    /// `urn:dicom:patient-id|<value>` or just `<value>`
    pub identifier: Option<String>,
    /// Patient name (partial match supported by underlying SQL LIKE filter)
    pub name: Option<String>,
    /// Birth date in FHIR format `YYYY-MM-DD`
    pub birthdate: Option<String>,
    #[serde(rename = "_id")]
    pub id: Option<String>,
}

pub async fn search_patient(
    State(state): State<Arc<AppState>>,
    Query(params): Query<PatientSearchParams>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let patient_id = params
        .identifier
        .as_deref()
        .map(|id| id.rfind('|').map_or(id, |pos| &id[pos + 1..]).to_string())
        .or_else(|| params.id.clone());

    // Convert FHIR birthdate YYYY-MM-DD → DICOM DA YYYYMMDD
    let birth_date = params
        .birthdate
        .as_deref()
        .map(|d| d.replace('-', ""));

    let filters = CfindFilters {
        patient_id,
        patient_name: params.name,
        patient_birth_date: birth_date,
        ..Default::default()
    };

    let rows = tokio::task::block_in_place(|| store.find_studies(&filters));
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let patients: Vec<serde_json::Value> = rows
        .iter()
        .filter(|row| seen.insert(row.patient_id.clone().unwrap_or_default()))
        .filter_map(|row| serde_json::to_value(study_row_to_patient(row)).ok())
        .collect();

    fhir_json(Bundle::searchset(patients))
}

pub async fn read_patient(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let rows = tokio::task::block_in_place(|| store.find_studies(&CfindFilters::default()));
    let rows = match rows {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    match rows
        .iter()
        .find(|row| patient_fhir_id(row.patient_id.as_deref()) == id)
        .map(study_row_to_patient)
    {
        Some(p) => fhir_json(p),
        None => fhir_error(StatusCode::NOT_FOUND, format!("Patient/{id} not found")),
    }
}

// ── ImagingStudy ──────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct ImagingStudySearchParams {
    /// Reference to patient: `Patient/<fhir-id>` or bare `<fhir-id>`
    pub patient: Option<String>,
    /// Study identifier: `urn:oid:<StudyUID>` or `urn:dicom:uid|<StudyUID>`
    pub identifier: Option<String>,
    /// StudyInstanceUID directly
    pub study: Option<String>,
    pub modality: Option<String>,
    #[serde(rename = "_id")]
    pub id: Option<String>,
    /// e.g. `ImagingStudy:patient` or `ImagingStudy:subject` — inlines Patient
    /// resources into the Bundle with `search.mode = "include"`.
    #[serde(rename = "_include")]
    pub include: Option<String>,
}

pub async fn search_imaging_study(
    State(state): State<Arc<AppState>>,
    Query(params): Query<ImagingStudySearchParams>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let endpoint = state.fhir_dicomweb_endpoint.clone();

    // Resolve study UID from any of the supported parameter forms
    let study_uid = params
        .id
        .clone()
        .or_else(|| {
            params.identifier.as_deref().map(|id| {
                id.strip_prefix("urn:oid:")
                    .or_else(|| id.rfind('|').map(|p| &id[p + 1..]))
                    .unwrap_or(id)
                    .to_string()
            })
        })
        .or_else(|| params.study.clone());

    // Resolve patient ID from FHIR patient reference or bare ID
    let patient_fhir = params.patient.as_deref().map(|p| {
        p.strip_prefix("Patient/").unwrap_or(p).to_string()
    });

    let filters = CfindFilters {
        study_instance_uid: study_uid,
        // patient search by fhir-id is only approximate here — the FHIR id is
        // derived from the patient_id, not stored verbatim. Pass it as patient_id
        // to filter; find_studies does an SQL LIKE match, so this works for
        // simple IDs that don't need sanitization.
        patient_id: patient_fhir,
        modality: params.modality,
        ..Default::default()
    };

    let studies = tokio::task::block_in_place(|| store.find_studies(&filters));
    let studies = match studies {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let include_patient = params.include.as_deref().is_some_and(|v| {
        v == "ImagingStudy:patient" || v == "ImagingStudy:subject"
    });

    let mut match_entries = Vec::new();
    let mut seen_patients: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut include_entries: Vec<serde_json::Value> = Vec::new();

    for study_row in &studies {
        let series_filters = CfindFilters {
            study_instance_uid: Some(study_row.study_instance_uid.clone()),
            ..Default::default()
        };
        let series_rows =
            tokio::task::block_in_place(|| store.find_series(&series_filters)).unwrap_or_default();

        let series: Vec<_> = series_rows.iter().map(series_row_to_summary).collect();
        let imaging_study = study_row_to_imaging_study(study_row, series, endpoint.as_deref());
        if let Ok(v) = serde_json::to_value(imaging_study) {
            match_entries.push(v);
        }

        if include_patient {
            let patient = study_row_to_patient(study_row);
            if seen_patients.insert(patient.id.clone())
                && let Ok(v) = serde_json::to_value(patient) {
                include_entries.push(v);
            }
        }
    }

    if include_entries.is_empty() {
        fhir_json(Bundle::searchset(match_entries))
    } else {
        fhir_json(Bundle::searchset_with_includes(match_entries, include_entries))
    }
}

pub async fn read_imaging_study(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let endpoint = state.fhir_dicomweb_endpoint.clone();

    let study_uid = if id == study_fhir_id(&id) {
        // FHIR ID == Study UID for DICOM studies
        id.clone()
    } else {
        return fhir_error(StatusCode::NOT_FOUND, format!("ImagingStudy/{id} not found"));
    };

    let filters = CfindFilters {
        study_instance_uid: Some(study_uid.clone()),
        ..Default::default()
    };
    let mut studies = match tokio::task::block_in_place(|| store.find_studies(&filters)) {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if studies.is_empty() {
        return fhir_error(StatusCode::NOT_FOUND, format!("ImagingStudy/{id} not found"));
    }
    let study_row = studies.remove(0);

    // Load all instances for this study, then group by series
    let inst_filters = CfindFilters {
        study_instance_uid: Some(study_uid.clone()),
        ..Default::default()
    };
    let instances = match tokio::task::block_in_place(|| store.find_instances(&inst_filters)) {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let series_filters = CfindFilters {
        study_instance_uid: Some(study_uid),
        ..Default::default()
    };
    let series_rows = match tokio::task::block_in_place(|| store.find_series(&series_filters)) {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut instances_by_series: HashMap<String, Vec<_>> = HashMap::new();
    for inst in &instances {
        instances_by_series
            .entry(inst.series_instance_uid.clone())
            .or_default()
            .push(instance_row_to_imaging_instance(inst));
    }

    let series: Vec<_> = series_rows
        .iter()
        .map(|s| {
            let insts = instances_by_series
                .remove(&s.series_instance_uid)
                .unwrap_or_default();
            series_row_to_imaging_series(s, insts)
        })
        .collect();

    let imaging_study = study_row_to_imaging_study(&study_row, series, endpoint.as_deref());
    fhir_json(imaging_study)
}
