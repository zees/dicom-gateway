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
//! C-FIND querying: translating a query identifier into [`CfindFilters`],
//! building the SQL WHERE clause (DICOM wildcard/range matching), and running
//! the STUDY/SERIES/IMAGE-level aggregate queries against the `instances` table.

use anyhow::Result;
use dicom_core::Tag;
use dicom_object::InMemDicomObject;
use std::collections::HashSet;

use super::rows::{CfindFilters, InstanceRow, SeriesRow, StudyRow};
use super::ArchiveStore;
use crate::dimse::scp::mapping::{
    TAG_ACCESSION_NUMBER, TAG_INSTANCE_NUMBER, TAG_MODALITIES_IN_STUDY, TAG_MODALITY,
    TAG_PATIENT_BIRTH_DATE, TAG_PATIENT_ID, TAG_PATIENT_NAME, TAG_PATIENT_SEX,
    TAG_PPS_START_DATE, TAG_PPS_START_TIME, TAG_REFERRING_PHYSICIAN_NAME,
    TAG_SERIES_DATE, TAG_SERIES_DESCRIPTION, TAG_SERIES_INSTANCE_UID, TAG_SERIES_NUMBER, TAG_SERIES_TIME,
    TAG_SOP_CLASS_UID, TAG_SOP_INSTANCE_UID,
    TAG_STUDY_DATE, TAG_STUDY_DESCRIPTION, TAG_STUDY_ID, TAG_STUDY_INSTANCE_UID, TAG_STUDY_TIME,
};

impl ArchiveStore {
    pub fn find_studies(&self, f: &CfindFilters) -> Result<Vec<StudyRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("patient_name", &f.patient_name, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);
        add_text_filter("patient_birth_date", &f.patient_birth_date, &mut wheres, &mut params);
        add_text_filter("patient_sex", &f.patient_sex, &mut wheres, &mut params);
        add_range_filter("study_date", &f.study_date, &mut wheres, &mut params);
        add_range_filter("study_time", &f.study_time, &mut wheres, &mut params);
        add_text_filter("accession_number", &f.accession_number, &mut wheres, &mut params);
        add_text_filter("study_description", &f.study_description, &mut wheres, &mut params);
        add_text_filter("study_id", &f.study_id, &mut wheres, &mut params);
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("referring_physician_name", &f.referring_physician_name, &mut wheres, &mut params);
        add_text_filter("modality", &f.modality, &mut wheres, &mut params);
        add_modalities_in_study_filter(&f.modalities_in_study, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        // Bare columns under GROUP BY yield an arbitrary row's value in SQLite, which
        // drops study-level attributes when some instances in the study omit them.
        // MAX() ignores NULLs, so any populated value wins for the group.
        let sql = format!(
            "SELECT study_instance_uid,
             MAX(patient_name), MAX(patient_id), MAX(patient_birth_date), MAX(patient_sex),
             MAX(study_date), MAX(study_time), MAX(accession_number),
             MAX(study_description), MAX(study_id),
             GROUP_CONCAT(DISTINCT modality) AS modalities_in_study,
             MAX(patient_age), MAX(referring_physician_name)
             FROM instances WHERE {} GROUP BY study_instance_uid",
            where_str
        );

        let conn = self.db.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(StudyRow {
                study_instance_uid: row.get(0)?,
                patient_name: row.get(1)?,
                patient_id: row.get(2)?,
                patient_birth_date: row.get(3)?,
                patient_sex: row.get(4)?,
                study_date: row.get(5)?,
                study_time: row.get(6)?,
                accession_number: row.get(7)?,
                study_description: row.get(8)?,
                study_id: row.get(9)?,
                modalities_in_study: row.get(10)?,
                patient_age: row.get(11)?,
                referring_physician_name: row.get(12)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn find_series(&self, f: &CfindFilters) -> Result<Vec<SeriesRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("patient_name", &f.patient_name, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);
        add_text_filter("modality", &f.modality, &mut wheres, &mut params);
        add_text_filter("series_description", &f.series_description, &mut wheres, &mut params);
        add_text_filter("series_instance_uid", &f.series_instance_uid, &mut wheres, &mut params);
        add_text_filter("series_number", &f.series_number, &mut wheres, &mut params);
        add_range_filter("series_date", &f.series_date, &mut wheres, &mut params);
        add_range_filter("series_time", &f.series_time, &mut wheres, &mut params);
        add_range_filter("pps_start_date", &f.pps_start_date, &mut wheres, &mut params);
        add_range_filter("pps_start_time", &f.pps_start_time, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        // Group by series and aggregate the rest: DISTINCT would emit duplicate rows
        // for one series when its instances disagree (e.g. some carry a description,
        // some don't). MAX() de-dups and fills each field from any instance that has it.
        let sql = format!(
            "SELECT series_instance_uid,
             MAX(study_instance_uid), MAX(modality),
             MAX(series_description), MAX(series_number),
             MAX(series_date), MAX(series_time), COUNT(*),
             MAX(pps_start_date), MAX(pps_start_time)
             FROM instances WHERE {} GROUP BY series_instance_uid",
            where_str
        );

        let conn = self.db.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(SeriesRow {
                series_instance_uid: row.get(0)?,
                study_instance_uid: row.get(1)?,
                modality: row.get(2)?,
                series_description: row.get(3)?,
                series_number: row.get(4)?,
                series_date: row.get(5)?,
                series_time: row.get(6)?,
                number_of_series_related_instances: row.get(7)?,
                pps_start_date: row.get(8)?,
                pps_start_time: row.get(9)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn find_instances(&self, f: &CfindFilters) -> Result<Vec<InstanceRow>> {
        let mut wheres: Vec<String> = Vec::new();
        let mut params: Vec<String> = Vec::new();
        add_text_filter("study_instance_uid", &f.study_instance_uid, &mut wheres, &mut params);
        add_text_filter("series_instance_uid", &f.series_instance_uid, &mut wheres, &mut params);
        add_text_filter("sop_instance_uid", &f.sop_instance_uid, &mut wheres, &mut params);
        add_text_filter("sop_class_uid", &f.sop_class_uid, &mut wheres, &mut params);
        add_text_filter("instance_number", &f.instance_number, &mut wheres, &mut params);
        add_text_filter("patient_id", &f.patient_id, &mut wheres, &mut params);

        let where_str = if wheres.is_empty() { "1".to_string() } else { wheres.join(" AND ") };
        let sql = format!(
            "SELECT sop_instance_uid, sop_class_uid, series_instance_uid, study_instance_uid,
             instance_number, content_date, content_time, image_position_patient, rows, cols,
             dose_type, dose_summation_type, dose_grid_scaling,
             structure_set_label, structure_set_name, structure_set_date, structure_set_time,
             rt_plan_label, rt_plan_name, rt_plan_date, rt_plan_time,
             rt_plan_geometry, plan_intent, treatment_site,
             patient_id, file_path, transfer_syntax, file_size,
             number_of_frames, bits_allocated
             FROM instances WHERE {}",
            where_str
        );

        let conn = self.db.get()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            Ok(InstanceRow {
                sop_instance_uid: row.get(0)?,
                sop_class_uid: row.get(1)?,
                series_instance_uid: row.get(2)?,
                study_instance_uid: row.get(3)?,
                instance_number: row.get(4)?,
                content_date: row.get(5)?,
                content_time: row.get(6)?,
                image_position_patient: row.get(7)?,
                rows: row.get(8)?,
                cols: row.get(9)?,
                dose_type: row.get(10)?,
                dose_summation_type: row.get(11)?,
                dose_grid_scaling: row.get(12)?,
                structure_set_label: row.get(13)?,
                structure_set_name: row.get(14)?,
                structure_set_date: row.get(15)?,
                structure_set_time: row.get(16)?,
                rt_plan_label: row.get(17)?,
                rt_plan_name: row.get(18)?,
                rt_plan_date: row.get(19)?,
                rt_plan_time: row.get(20)?,
                rt_plan_geometry: row.get(21)?,
                plan_intent: row.get(22)?,
                treatment_site: row.get(23)?,
                patient_id: row.get(24)?,
                file_path: row.get(25)?,
                transfer_syntax: row.get(26)?,
                file_size: row.get(27)?,
                number_of_frames: row.get(28)?,
                bits_allocated: row.get(29)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

// ── C-FIND filter extraction ──────────────────────────────────────────────────

pub fn cfind_to_archive_filters(identifier: &InMemDicomObject) -> CfindFilters {
    CfindFilters {
        patient_name:       tag_filter_value(identifier, TAG_PATIENT_NAME),
        patient_id:         tag_filter_value(identifier, TAG_PATIENT_ID),
        patient_birth_date: tag_filter_value(identifier, TAG_PATIENT_BIRTH_DATE),
        patient_sex:        tag_filter_value(identifier, TAG_PATIENT_SEX),
        study_date:         tag_filter_value(identifier, TAG_STUDY_DATE),
        study_time:         tag_filter_value(identifier, TAG_STUDY_TIME),
        accession_number:   tag_filter_value(identifier, TAG_ACCESSION_NUMBER),
        study_description:  tag_filter_value(identifier, TAG_STUDY_DESCRIPTION),
        study_id:           tag_filter_value(identifier, TAG_STUDY_ID),
        study_instance_uid: tag_filter_value(identifier, TAG_STUDY_INSTANCE_UID),
        referring_physician_name: tag_filter_value(identifier, TAG_REFERRING_PHYSICIAN_NAME),
        modality:           tag_filter_value(identifier, TAG_MODALITY),
        modalities_in_study: tag_filter_value(identifier, TAG_MODALITIES_IN_STUDY),
        series_description: tag_filter_value(identifier, TAG_SERIES_DESCRIPTION),
        series_instance_uid:tag_filter_value(identifier, TAG_SERIES_INSTANCE_UID),
        series_number:      tag_filter_value(identifier, TAG_SERIES_NUMBER),
        series_date:        tag_filter_value(identifier, TAG_SERIES_DATE),
        series_time:        tag_filter_value(identifier, TAG_SERIES_TIME),
        pps_start_date:     tag_filter_value(identifier, TAG_PPS_START_DATE),
        pps_start_time:     tag_filter_value(identifier, TAG_PPS_START_TIME),
        sop_class_uid:      tag_filter_value(identifier, TAG_SOP_CLASS_UID),
        sop_instance_uid:   tag_filter_value(identifier, TAG_SOP_INSTANCE_UID),
        instance_number:    tag_filter_value(identifier, TAG_INSTANCE_NUMBER),
    }
}

fn tag_filter_value(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let val = obj.element(tag).ok()?.value().to_str().ok()?;
    let v = val.trim();
    if v.is_empty() || v == "*" { None } else { Some(v.to_string()) }
}

/// Collect all tags present in a C-FIND identifier dataset.
/// These are the attributes the SCU wants returned.
pub fn requested_tags(identifier: &InMemDicomObject) -> HashSet<Tag> {
    identifier.iter().map(|e| e.header().tag).collect()
}

// ── SQL filter helpers ────────────────────────────────────────────────────────

fn add_text_filter(
    field: &str,
    val: &Option<String>,
    wheres: &mut Vec<String>,
    params: &mut Vec<String>,
) {
    let Some(val) = val else { return };
    let val = val.trim();
    if val.is_empty() || val == "*" { return; }
    let (pattern, is_like) = dicom_to_sql_like(val);
    if is_like {
        wheres.push(format!("{} LIKE ? ESCAPE '\\'", field));
    } else {
        wheres.push(format!("{} = ?", field));
    }
    params.push(pattern);
}

// Range matching for DICOM DA (YYYYMMDD) and TM (HHMMSS) values. Both are
// zero-padded and lexicographically ordered, so SQL BETWEEN/<=/>= work directly.
// Non-range values fall through to the LIKE/exact text matcher.
fn add_range_filter(
    field: &str,
    val: &Option<String>,
    wheres: &mut Vec<String>,
    params: &mut Vec<String>,
) {
    let Some(val) = val else { return };
    let val = val.trim();
    if val.is_empty() || val == "*" { return; }

    if val.contains('-') && val.chars().all(|c| c.is_ascii_digit() || c == '-')
        && let Some((start, end)) = val.split_once('-') {
            match (start.is_empty(), end.is_empty()) {
                (false, false) => {
                    wheres.push(format!("{} BETWEEN ? AND ?", field));
                    params.push(start.to_string());
                    params.push(end.to_string());
                    return;
                }
                (true, false) => {
                    wheres.push(format!("{} <= ?", field));
                    params.push(end.to_string());
                    return;
                }
                (false, true) => {
                    wheres.push(format!("{} >= ?", field));
                    params.push(start.to_string());
                    return;
                }
                (true, true) => return,
            }
        }
    add_text_filter(field, &Some(val.to_string()), wheres, params);
}

/// ModalitiesInStudy matches a study holding *any* of the listed modalities
/// (multiple values separated by `\` in C-FIND, `,` in QIDO-RS).
///
/// A subquery rather than a filter on `modality` itself: that would also drop
/// the study's other modalities from the ModalitiesInStudy it returns.
fn add_modalities_in_study_filter(
    val: &Option<String>,
    wheres: &mut Vec<String>,
    params: &mut Vec<String>,
) {
    let Some(val) = val else { return };
    let values: Vec<&str> = val.split(['\\', ',']).map(str::trim).filter(|v| !v.is_empty()).collect();
    // Any one value matching everything leaves nothing to filter.
    if values.is_empty() || values.contains(&"*") { return; }
    let alternatives: Vec<&str> = values
        .iter()
        .map(|v| {
            let (pattern, is_like) = dicom_to_sql_like(v);
            params.push(pattern);
            if is_like { "modality LIKE ? ESCAPE '\\'" } else { "modality = ?" }
        })
        .collect();
    wheres.push(format!(
        "study_instance_uid IN (SELECT study_instance_uid FROM instances WHERE {})",
        alternatives.join(" OR ")
    ));
}

pub(super) fn dicom_to_sql_like(value: &str) -> (String, bool) {
    let has_wildcard = value.contains('*') || value.contains('?');
    if !has_wildcard {
        // Compared with `=`, where `%` and `_` are ordinary characters: escaping
        // them would stop an ID like `2016_8_12` from ever matching itself.
        return (value.to_string(), false);
    }
    let pattern: String = value.chars().flat_map(|c| match c {
        '%' => vec!['\\', '%'],
        '_' => vec!['\\', '_'],
        '*' => vec!['%'],
        '?' => vec!['_'],
        other => vec![other],
    }).collect();
    (pattern, has_wildcard)
}
