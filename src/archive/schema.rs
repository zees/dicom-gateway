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
//! SQLite schema DDL for the local archive: the `instances` table (one row per
//! stored SOP Instance), the `fhir_subscriptions` table, the `changes` table
//! backing the `/changes` feed, the `instance_attrs` cache, and the additive column migrations applied to
//! pre-existing databases.

pub(super) const CREATE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS instances (
    sop_instance_uid        TEXT NOT NULL PRIMARY KEY,
    sop_class_uid           TEXT NOT NULL,
    transfer_syntax         TEXT NOT NULL,
    file_path               TEXT NOT NULL,
    study_instance_uid      TEXT NOT NULL,
    study_date              TEXT,
    study_time              TEXT,
    accession_number        TEXT,
    study_description       TEXT,
    study_id                TEXT,
    patient_name            TEXT,
    patient_id              TEXT,
    issuer_of_patient_id    TEXT,
    patient_birth_date      TEXT,
    patient_sex             TEXT,
    patient_age             TEXT,
    series_instance_uid     TEXT NOT NULL,
    series_number           TEXT,
    series_description      TEXT,
    series_date             TEXT,
    series_time             TEXT,
    modality                TEXT,
    instance_number         TEXT,
    content_date            TEXT,
    content_time            TEXT,
    image_position_patient  TEXT,
    rows                    TEXT,
    cols                    TEXT,
    dose_type               TEXT,
    dose_summation_type     TEXT,
    dose_grid_scaling       TEXT,
    structure_set_label     TEXT,
    structure_set_name      TEXT,
    structure_set_date      TEXT,
    structure_set_time      TEXT,
    rt_plan_label           TEXT,
    rt_plan_name            TEXT,
    rt_plan_date            TEXT,
    rt_plan_time            TEXT,
    rt_plan_geometry        TEXT,
    plan_intent             TEXT,
    treatment_site          TEXT,
    file_size               INTEGER,
    referring_physician_name TEXT,
    pps_start_date          TEXT,
    pps_start_time          TEXT,
    number_of_frames        TEXT,
    bits_allocated          TEXT
);
CREATE INDEX IF NOT EXISTS idx_study_uid   ON instances(study_instance_uid);
CREATE INDEX IF NOT EXISTS idx_series_uid  ON instances(series_instance_uid);
CREATE INDEX IF NOT EXISTS idx_patient_id  ON instances(patient_id);
CREATE INDEX IF NOT EXISTS idx_study_date  ON instances(study_date);
";

/// Attributes read from an instance's file for an IMAGE-level query (plan 37):
/// one row per instance and top-level tag. `value` is the element alone as an
/// Explicit VR Little Endian dataset in UTF-8, NULL when the instance has no
/// such element. A row whose `file_size` is not the instance's counts as
/// missing.
pub(super) const CREATE_INSTANCE_ATTRS_SQL: &str = "
CREATE TABLE IF NOT EXISTS instance_attrs (
    sop_instance_uid TEXT    NOT NULL,
    tag              INTEGER NOT NULL,
    value            BLOB,
    file_size        INTEGER NOT NULL,
    PRIMARY KEY (sop_instance_uid, tag)
);
";

pub(super) const CREATE_SUBSCRIPTIONS_SQL: &str = "
CREATE TABLE IF NOT EXISTS fhir_subscriptions (
    id            TEXT NOT NULL PRIMARY KEY,
    status        TEXT NOT NULL DEFAULT 'requested',
    criteria      TEXT NOT NULL,
    reason        TEXT NOT NULL DEFAULT '',
    endpoint      TEXT NOT NULL,
    payload_type  TEXT NOT NULL DEFAULT 'application/fhir+json',
    headers       TEXT NOT NULL DEFAULT '[]',
    created_at    INTEGER NOT NULL,
    error_message TEXT
);
";

pub(super) const CREATE_CHANGES_SQL: &str = "
CREATE TABLE IF NOT EXISTS changes (
    seq                 INTEGER PRIMARY KEY AUTOINCREMENT,
    change_type         TEXT    NOT NULL,
    patient_id          TEXT,
    study_instance_uid  TEXT,
    series_instance_uid TEXT,
    sop_instance_uid    TEXT,
    recorded_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_changes_patient ON changes(patient_id, seq);
";

/// The patient operation journal (plan 32): one row per operation, one per
/// instance it covers. The files hold the per-instance history; this groups it.
pub(super) const CREATE_PATIENT_OPS_SQL: &str = "
CREATE TABLE IF NOT EXISTS patient_ops (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    op_key       TEXT    NOT NULL UNIQUE,
    kind         TEXT    NOT NULL,
    undoes       INTEGER REFERENCES patient_ops(id),
    undone_by    INTEGER REFERENCES patient_ops(id),
    state        TEXT    NOT NULL,
    new_values   TEXT    NOT NULL,
    summary      TEXT    NOT NULL,
    requested_by TEXT    NOT NULL,
    created_at   INTEGER NOT NULL,
    finished_at  INTEGER,
    total        INTEGER NOT NULL DEFAULT 0,
    changed      INTEGER NOT NULL DEFAULT 0,
    unchanged    INTEGER NOT NULL DEFAULT 0,
    failed       INTEGER NOT NULL DEFAULT 0,
    errors       TEXT    NOT NULL DEFAULT '[]'
);
CREATE TABLE IF NOT EXISTS patient_op_instances (
    op_id            INTEGER NOT NULL REFERENCES patient_ops(id),
    sop_instance_uid TEXT    NOT NULL,
    state            TEXT    NOT NULL,
    PRIMARY KEY (op_id, sop_instance_uid)
);
CREATE INDEX IF NOT EXISTS idx_patient_op_instances_sop ON patient_op_instances(sop_instance_uid);
";

/// Run for existing databases to add new columns. Each statement is executed
/// individually; errors (e.g. "duplicate column name") are silently ignored.
pub(super) const MIGRATE_ADD_COLUMNS: &[&str] = &[
    "ALTER TABLE instances ADD COLUMN patient_age TEXT",
    "ALTER TABLE instances ADD COLUMN series_date TEXT",
    "ALTER TABLE instances ADD COLUMN series_time TEXT",
    "ALTER TABLE instances ADD COLUMN content_date TEXT",
    "ALTER TABLE instances ADD COLUMN content_time TEXT",
    "ALTER TABLE instances ADD COLUMN image_position_patient TEXT",
    "ALTER TABLE instances ADD COLUMN rows TEXT",
    "ALTER TABLE instances ADD COLUMN cols TEXT",
    "ALTER TABLE instances ADD COLUMN dose_type TEXT",
    "ALTER TABLE instances ADD COLUMN dose_summation_type TEXT",
    "ALTER TABLE instances ADD COLUMN dose_grid_scaling TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_label TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_name TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_date TEXT",
    "ALTER TABLE instances ADD COLUMN structure_set_time TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_label TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_name TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_date TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_time TEXT",
    "ALTER TABLE instances ADD COLUMN rt_plan_geometry TEXT",
    "ALTER TABLE instances ADD COLUMN plan_intent TEXT",
    "ALTER TABLE instances ADD COLUMN treatment_site TEXT",
    "ALTER TABLE instances ADD COLUMN issuer_of_patient_id TEXT",
    // Bytes on disk; NULL on rows indexed before it existed, until the startup
    // reconcile or a size query fills it in.
    "ALTER TABLE instances ADD COLUMN file_size INTEGER",
    // NULL on rows indexed before they existed, until the startup backfill
    // reads them; '' when the file has no such attribute.
    "ALTER TABLE instances ADD COLUMN referring_physician_name TEXT",
    "ALTER TABLE instances ADD COLUMN pps_start_date TEXT",
    "ALTER TABLE instances ADD COLUMN pps_start_time TEXT",
    // The same: QIDO-RS default return keys of an instance search.
    "ALTER TABLE instances ADD COLUMN number_of_frames TEXT",
    "ALTER TABLE instances ADD COLUMN bits_allocated TEXT",
];
