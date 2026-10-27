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
//! Audit repository schema. A database of its own, never the archive index:
//! deleting studies or merging patients must not touch the audit log.

use anyhow::{Context, Result};
use rusqlite::Connection;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS records (
    seq            INTEGER PRIMARY KEY,
    received_at    INTEGER NOT NULL,   -- ms since epoch, gateway clock
    event_time     INTEGER,            -- ms since epoch, from the message
    origin         TEXT    NOT NULL,   -- 'local' | peer address
    origin_subject TEXT,               -- TLS client certificate subject
    transport      TEXT    NOT NULL,   -- 'local' | 'tls' | 'udp' | 'fhir'
    format         TEXT    NOT NULL,   -- 'dicom-xml' | 'fhir-json' | 'other'
    event_id       TEXT,               -- code^system
    event_types    TEXT,               -- JSON array of code^system
    action         TEXT,
    outcome        INTEGER,
    source_id      TEXT,
    site_id        TEXT,
    parse_error    TEXT,
    truncated      INTEGER NOT NULL DEFAULT 0,
    raw            BLOB    NOT NULL,
    hash           BLOB    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_records_time   ON records(event_time);
CREATE INDEX IF NOT EXISTS idx_records_event  ON records(event_id, event_time);
CREATE INDEX IF NOT EXISTS idx_records_source ON records(source_id, event_time);

CREATE TABLE IF NOT EXISTS participants (
    seq              INTEGER NOT NULL,
    user_id          TEXT,
    alt_user_id      TEXT,
    user_name        TEXT,
    is_requestor     INTEGER,
    role             TEXT,
    net_access_point TEXT
);
CREATE INDEX IF NOT EXISTS idx_participants_seq  ON participants(seq);
CREATE INDEX IF NOT EXISTS idx_participants_user ON participants(user_id);

CREATE TABLE IF NOT EXISTS objects (
    seq     INTEGER NOT NULL,
    type    INTEGER,
    role    INTEGER,
    id_type TEXT,
    id      TEXT,
    name    TEXT
);
CREATE INDEX IF NOT EXISTS idx_objects_seq ON objects(seq);
CREATE INDEX IF NOT EXISTS idx_objects_id  ON objects(id_type, id);

-- Where the hash chain starts: the last pruned record, or seq 0 with a zero
-- hash before anything was pruned.
CREATE TABLE IF NOT EXISTS chain (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    anchor_seq  INTEGER NOT NULL,
    anchor_hash BLOB    NOT NULL
);
INSERT OR IGNORE INTO chain (id, anchor_seq, anchor_hash) VALUES (1, 0, zeroblob(32));
"#;

pub(super) fn init(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA).context("Cannot create the audit repository schema")
}
