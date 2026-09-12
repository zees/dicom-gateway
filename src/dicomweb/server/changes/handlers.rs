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
//! `GET {mount}/changes` — the **non-standard** change feed for the local
//! archive (not part of PS3.18).
//!
//! A client holds the `last` from its previous response and passes it back as
//! `since`; the answer is usually empty. Omitting `since` establishes a cursor
//! at the current head without replaying history.
//!
//! The route is registered only when the archive backend is active and
//! `[archive] changes` is true, so a gateway that does not serve the feed
//! answers 404 rather than pretending nothing ever changes.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
};
use serde::Serialize;
use tracing::{error, warn};

use crate::{
    archive::{ArchiveStore, ChangeRow},
    backend::Backend,
    AppState,
};

/// Server-side ceiling on `limit`, so one client cannot ask for the whole log.
const MAX_LIMIT: usize = 1000;
const DEFAULT_LIMIT: usize = 100;
/// Ceiling on distinct patients at `level=patient`. Exceeding it means
/// "effectively everything changed", which a full refresh answers better than
/// a list would.
const MAX_PATIENT_GROUPS: usize = 1000;

#[derive(Serialize)]
struct ChangeEntry {
    seq: i64,
    #[serde(rename = "type")]
    change_type: String,
    patient_id: Option<String>,
    study_instance_uid: Option<String>,
    series_instance_uid: Option<String>,
    sop_instance_uid: Option<String>,
    time: String,
}

#[derive(Serialize)]
struct InstanceLevelResponse {
    changes: Vec<ChangeEntry>,
    last: i64,
    done: bool,
    truncated: bool,
}

#[derive(Serialize)]
struct PatientLevelResponse {
    patients: Vec<String>,
    last: i64,
    done: bool,
    truncated: bool,
}

#[derive(Serialize)]
struct ChangedSeriesEntry {
    patient_id: String,
    study_instance_uid: String,
    series_instance_uid: String,
}

#[derive(Serialize)]
struct SeriesLevelResponse {
    series: Vec<ChangedSeriesEntry>,
    last: i64,
    done: bool,
    truncated: bool,
}

/// How far the feed collapses before answering.
///
/// `Instance` is the raw log. The other two are `GROUP BY`s that let a client
/// learn *where* something changed without paging through one row per stored
/// instance — the difference between one response and thirty for a bulk send.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Instance,
    Patient,
    Series,
}

fn bad_request(detail: impl std::fmt::Display) -> Response {
    (StatusCode::BAD_REQUEST, detail.to_string()).into_response()
}

fn rfc3339(unix_secs: i64) -> String {
    chrono::DateTime::from_timestamp(unix_secs, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn to_entry(row: ChangeRow) -> ChangeEntry {
    ChangeEntry {
        seq: row.seq,
        change_type: row.change_type,
        patient_id: row.patient_id,
        study_instance_uid: row.study_instance_uid,
        series_instance_uid: row.series_instance_uid,
        sop_instance_uid: row.sop_instance_uid,
        time: rfc3339(row.recorded_at),
    }
}

/// Whether entries the client asked for are already gone from the log.
///
/// `oldest` is the lowest retained `seq`, so entries `since + 1 ..= oldest - 1`
/// were pruned. No loss iff `since + 1 >= oldest`. A client with no cursor
/// (`since == 0`) is establishing one and has lost nothing.
fn retention_lost(since: i64, oldest: i64) -> bool {
    since > 0 && since < oldest - 1
}

/// `GET {mount}/changes?since=&limit=&patient=&level=`
pub async fn get_changes(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Backend::LocalArchive(store) = state.backend.as_ref() else {
        // Unreachable while the route is registered only for the archive
        // backend, but a feed that silently reported nothing would be worse.
        return (StatusCode::NOT_FOUND, "The change feed requires the local archive backend")
            .into_response();
    };
    let store = Arc::clone(store);

    // `since` absent means "give me the current head and no changes" — how a
    // client establishes a cursor without replaying the whole log.
    let since = match params.get("since").map(|v| v.parse::<i64>()) {
        None => None,
        Some(Ok(n)) if n >= 0 => Some(n),
        Some(_) => return bad_request("Invalid 'since': expected a non-negative integer"),
    };

    let limit = match params.get("limit").map(|v| v.parse::<usize>()) {
        None => DEFAULT_LIMIT,
        Some(Ok(n)) if n > 0 => n.min(MAX_LIMIT),
        Some(_) => return bad_request("Invalid 'limit': expected a positive integer"),
    };

    let patient = params.get("patient").cloned();

    let level = match params.get("level").map(String::as_str).unwrap_or("instance") {
        "instance" => Level::Instance,
        "patient" => Level::Patient,
        "series" => Level::Series,
        other => {
            return bad_request(format!(
                "Unknown 'level': {other} (expected instance|patient|series)"
            ));
        }
    };

    let result = tokio::task::block_in_place(|| {
        read_feed(&store, since, limit, patient.as_deref(), level)
    });

    match result {
        Ok(response) => response,
        Err(e) => {
            error!(error = %e, "Change feed query failed");
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

fn read_feed(
    store: &ArchiveStore,
    since: Option<i64>,
    limit: usize,
    patient: Option<&str>,
    level: Level,
) -> anyhow::Result<Response> {
    // Read the head *before* the rows and bind the query to it. The other order
    // would let a change that arrived mid-query land above the `last` handed to
    // the client, and be skipped forever on its next poll.
    let head = store.changes_head()?;

    let Some(since) = since else {
        return Ok(match level {
            Level::Patient => {
                Json(PatientLevelResponse { patients: vec![], last: head, done: true, truncated: false })
                    .into_response()
            }
            Level::Series => {
                Json(SeriesLevelResponse { series: vec![], last: head, done: true, truncated: false })
                    .into_response()
            }
            Level::Instance => {
                Json(InstanceLevelResponse { changes: vec![], last: head, done: true, truncated: false })
                    .into_response()
            }
        });
    };

    // Both ways of losing a change — pruned by retention, or dropped by a
    // lagging recorder — reach the client as the same signal: your view is
    // stale, refresh it.
    let truncated = retention_lost(since, store.changes_oldest_cached())
        || store.changes_lagged_in_range(since, head)?;

    if level == Level::Series {
        let mut series = store.query_changed_series(since, head, patient, MAX_PATIENT_GROUPS)?;
        // Same reasoning as the patient level below: not paginated, and over the
        // cap an empty list plus `truncated` beats a partial answer. The cap is
        // shared because a client over either limit wants the same refresh.
        let over_cap = series.len() > MAX_PATIENT_GROUPS;
        if over_cap {
            warn!(
                since,
                head, "Change feed: more than {MAX_PATIENT_GROUPS} series changed; asking the client to refresh"
            );
            series.clear();
        }
        return Ok(Json(SeriesLevelResponse {
            series: series
                .into_iter()
                .map(|s| ChangedSeriesEntry {
                    patient_id: s.patient_id,
                    study_instance_uid: s.study_instance_uid,
                    series_instance_uid: s.series_instance_uid,
                })
                .collect(),
            last: head,
            done: true,
            truncated: truncated || over_cap,
        })
        .into_response());
    }

    if level == Level::Patient {
        let mut patients =
            store.query_changed_patients(since, head, patient, MAX_PATIENT_GROUPS)?;
        // Deliberately not paginated: the number of *distinct* patients touched
        // since a cursor is small by nature, and paginating a grouped query has
        // a subtle skip-a-row failure mode. Over the cap, an empty list plus
        // `truncated` tells the client to refresh — the right answer to
        // "everything changed" anyway.
        let over_cap = patients.len() > MAX_PATIENT_GROUPS;
        if over_cap {
            warn!(since, head, "Change feed: more than {MAX_PATIENT_GROUPS} patients changed; asking the client to refresh");
            patients.clear();
        }
        return Ok(Json(PatientLevelResponse {
            patients,
            last: head,
            done: true,
            truncated: truncated || over_cap,
        })
        .into_response());
    }

    // One row over the limit tells us whether more is already waiting, without
    // a second COUNT query.
    let mut rows = store.query_changes(since, head, patient, limit.saturating_add(1))?;
    let done = rows.len() <= limit;
    rows.truncate(limit);

    // When the limit cut the result short, `last` must be the last row actually
    // returned or the entries in between would be skipped. Once the client has
    // consumed everything up to `head`, `last` is the head itself — so a
    // patient-filtered client does not re-scan another patient's entries on
    // every poll.
    let last = if done { head } else { rows.last().map(|r| r.seq).unwrap_or(head) };

    Ok(Json(InstanceLevelResponse {
        changes: rows.into_iter().map(to_entry).collect(),
        last,
        done,
        truncated,
    })
    .into_response())
}
