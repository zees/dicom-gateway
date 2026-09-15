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
//! FHIR R4 Subscription resource: CRUD handlers and REST-hook delivery task.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{rejection::JsonRejection, OriginalUri, Path, RawQuery, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::{debug, error, info, warn};

use crate::{
    app_state::AppState,
    archive::{CfindFilters, SubscriptionRow},
    backend::Backend,
    tui::state::SubscriptionEvent,
};
use super::{
    mapping::{patient_fhir_id, series_row_to_summary, study_row_to_imaging_study, study_row_to_patient},
    types::{Bundle, BundleEntry, BundleEntrySearch, HistoryBundle, OperationOutcome, Subscription},
};

/// Resource types accepted in `Subscription.criteria`.
const SUPPORTED_RESOURCE_TYPES: &[&str] = &["Patient", "ImagingStudy"];

/// (subscription_id, forwarded_headers, endpoint_url, notification_bundle)
/// The bundle is `None` for subscriptions created without `channel.payload` —
/// those receive an empty-body notification per FHIR R4.
type PendingDeliveries = Vec<(String, Vec<String>, String, Option<HistoryBundle>)>;

const FHIR_JSON_TYPE: &str = "application/fhir+json";

fn fhir_json<T: serde::Serialize>(value: T) -> Response {
    ([(header::CONTENT_TYPE, FHIR_JSON_TYPE)], Json(value)).into_response()
}

fn fhir_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, FHIR_JSON_TYPE)], msg.into()).into_response()
}

/// Return an HTTP error with a FHIR `OperationOutcome` JSON body.
fn fhir_outcome_error(
    status: StatusCode,
    code: &str,
    diagnostics: impl Into<String>,
) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, FHIR_JSON_TYPE)],
        Json(OperationOutcome::error(code, diagnostics)),
    )
        .into_response()
}

/// Validate that `criteria` has the FHIR R4 form `{ResourceType}?[params]`.
///
/// Returns the resource-type prefix on success, or a diagnostic string on failure.
/// The diagnostic wording mirrors HAPI's `HAPI-0014` so existing clients can match it.
fn parse_subscription_criteria(criteria: &str) -> Result<&str, String> {
    const FORM_DIAGNOSTIC: &str =
        "Subscription.criteria must be in the form \"{Resource Type}?[params]\"";

    let Some(idx) = criteria.find('?') else {
        return Err(FORM_DIAGNOSTIC.into());
    };
    let resource = &criteria[..idx];
    if resource.is_empty() || !resource.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(FORM_DIAGNOSTIC.into());
    }
    if !SUPPORTED_RESOURCE_TYPES.contains(&resource) {
        return Err(format!(
            "Subscription.criteria references unsupported resource type \"{resource}\" — supported: {}",
            SUPPORTED_RESOURCE_TYPES.join(", ")
        ));
    }

    // Reject criteria params the event matcher cannot evaluate. Accepting
    // them would store a subscription that never fires — fail at create
    // instead so the client learns immediately.
    let supported_params: &[&str] = match resource {
        "ImagingStudy" => &["patient", "subject", "_id", "identifier"],
        _ => &["_id", "identifier"],
    };
    for pair in criteria[idx + 1..].split('&') {
        if pair.is_empty() { continue; }
        let Some((key, _)) = pair.split_once('=') else {
            return Err(format!("Subscription.criteria has a malformed parameter \"{pair}\""));
        };
        let key = key.trim();
        if !supported_params.contains(&key) {
            return Err(format!(
                "Subscription.criteria parameter \"{key}\" is not supported for {resource} — supported: {}",
                supported_params.join(", ")
            ));
        }
    }
    Ok(resource)
}

// ── Helpers ───────────────────────────────────────────────────────────────────

#[allow(clippy::result_large_err)]
fn require_archive(state: &AppState) -> Result<Arc<crate::archive::ArchiveStore>, Response> {
    match state.backend.as_ref() {
        Backend::LocalArchive(store) => Ok(Arc::clone(store)),
        _ => Err(fhir_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "FHIR subscriptions require backend.mode = \"archive\"",
        )),
    }
}

fn subscription_to_row(sub: &Subscription, id: &str) -> SubscriptionRow {
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    SubscriptionRow {
        id: id.to_string(),
        // The delivery task runs whenever the FHIR frontend is mounted, so a
        // validated subscription is live immediately: activate at create
        // rather than leaving clients polling a "requested" that only flips
        // on the next ingest event.
        status: "active".to_string(),
        criteria: sub.criteria.clone(),
        reason: sub.reason.clone(),
        endpoint: sub.channel.endpoint.clone(),
        // The DB column is NOT NULL; empty string encodes "no payload".
        payload_type: sub.channel.payload.clone().unwrap_or_default(),
        headers: serde_json::to_string(&sub.channel.header).unwrap_or_else(|_| "[]".into()),
        created_at,
        error_message: None,
    }
}

fn row_to_subscription(row: &SubscriptionRow) -> Subscription {
    let header: Vec<String> =
        serde_json::from_str(&row.headers).unwrap_or_default();
    Subscription {
        resource_type: "Subscription".into(),
        id: Some(row.id.clone()),
        status: row.status.clone(),
        reason: row.reason.clone(),
        criteria: row.criteria.clone(),
        channel: super::types::SubscriptionChannel {
            channel_type: "rest-hook".into(),
            endpoint: row.endpoint.clone(),
            payload: (!row.payload_type.is_empty()).then(|| row.payload_type.clone()),
            header,
        },
    }
}

// ── Criteria matching ─────────────────────────────────────────────────────────

/// Extract the value from a FHIR token (`system|value` or bare `value`),
/// additionally stripping a `urn:oid:` prefix (used in study identifiers).
fn token_value(token: &str) -> &str {
    let after_pipe = token.rfind('|').map_or(token, |p| &token[p + 1..]);
    after_pipe.strip_prefix("urn:oid:").unwrap_or(after_pipe).trim()
}

/// Returns true when `criteria` matches the given study/patient.
///
/// `patient_id` is the sanitized FHIR Patient id (used for `_id` and
/// reference params); `raw_patient_id` is the unmodified DICOM PatientID
/// (used for `identifier` tokens, which carry the raw value).
pub fn matches_criteria(
    criteria: &str,
    study_uid: &str,
    patient_id: &str,
    raw_patient_id: &str,
) -> bool {
    let (resource_type, query) = match criteria.split_once('?') {
        Some((rt, q)) => (rt, Some(q)),
        None => (criteria, None),
    };

    match resource_type.trim() {
        "ImagingStudy" => {
            let Some(q) = query else { return true };
            for pair in q.split('&') {
                if pair.is_empty() { continue; }
                let Some((key, val)) = pair.split_once('=') else { return false };
                match key.trim() {
                    "patient" | "subject" => {
                        let expected = val.trim().strip_prefix("Patient/").unwrap_or(val.trim());
                        if patient_id != expected {
                            return false;
                        }
                    }
                    "_id" => {
                        if study_uid != val.trim() {
                            return false;
                        }
                    }
                    // e.g. identifier=urn:dicom:uid|1.2.3 or identifier=urn:oid:1.2.3
                    "identifier" => {
                        if study_uid != token_value(val) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            true
        }
        "Patient" => {
            let Some(q) = query else { return !patient_id.is_empty() };
            for pair in q.split('&') {
                if pair.is_empty() { continue; }
                let Some((key, val)) = pair.split_once('=') else { return false };
                match key.trim() {
                    "_id" => {
                        if patient_id != val.trim() {
                            return false;
                        }
                    }
                    // e.g. identifier=P001 or identifier=urn:dicom:patient-id|P001,
                    // matched against the raw DICOM PatientID.
                    "identifier" => {
                        if raw_patient_id != token_value(val) {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            !patient_id.is_empty()
        }
        _ => false,
    }
}

// ── Subscription search ───────────────────────────────────────────────────────

/// Search parameters accepted for Subscription (search and `If-None-Exist`).
/// `_count` is a result modifier, not a match constraint — accepted so that
/// standard clients (`GET /Subscription?_count=200`) are not rejected.
const SUPPORTED_SEARCH_PARAMS: &[&str] =
    &["_id", "criteria", "status", "url", "type", "payload", "_count"];

/// Parse a form-urlencoded query/`If-None-Exist` value into decoded pairs,
/// rejecting parameter names we cannot match on. Ignoring an unsupported
/// parameter would silently broaden a conditional create, so it is an error.
fn parse_subscription_search(query: &str) -> Result<Vec<(String, String)>, String> {
    let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if pairs.is_empty() {
        return Err("search must contain at least one parameter".into());
    }
    for (name, _) in &pairs {
        if !SUPPORTED_SEARCH_PARAMS.contains(&name.as_str()) {
            return Err(format!(
                "unsupported Subscription search parameter \"{name}\" — supported: {}",
                SUPPORTED_SEARCH_PARAMS.join(", ")
            ));
        }
    }
    Ok(pairs)
}

/// True when `row` matches every pair of a parsed Subscription search.
fn subscription_matches_search(row: &SubscriptionRow, pairs: &[(String, String)]) -> bool {
    pairs.iter().all(|(name, value)| match name.as_str() {
        "_id" => row.id == *value,
        "criteria" => row.criteria == *value,
        "status" => row.status == *value,
        "url" => row.endpoint == *value,
        "type" => value == "rest-hook",
        "payload" => row.payload_type == *value,
        "_count" => true,
        _ => false,
    })
}

/// Result limit from a parsed search (`_count`); last occurrence wins.
fn search_count_limit(pairs: &[(String, String)]) -> Option<usize> {
    pairs
        .iter()
        .rev()
        .find(|(name, _)| name == "_count")
        .and_then(|(_, v)| v.parse().ok())
}

// ── HTTP handlers ─────────────────────────────────────────────────────────────

/// Absolute URL of a created resource for the `Location` response header.
///
/// FHIR expects `[base]/[type]/[id]`. `request_path` is the original request
/// URI (e.g. `/fhir/Subscription`), which already includes the configured
/// mount path. Falls back to the bare path when the client sent no Host
/// header — never hardcode the mount point.
fn created_location(scheme: &str, host: Option<&str>, request_path: &str, id: &str) -> String {
    let path = request_path.trim_end_matches('/');
    match host {
        Some(h) => format!("{scheme}://{h}{path}/{id}"),
        None => format!("{path}/{id}"),
    }
}

pub async fn create_subscription(
    State(state): State<Arc<AppState>>,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    body: Result<Json<Subscription>, JsonRejection>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    // Malformed / non-conforming JSON body → FHIR OperationOutcome instead of
    // axum's plain-text rejection, so FHIR clients can parse the error.
    let Json(body) = match body {
        Ok(b) => b,
        Err(rej) => return fhir_outcome_error(rej.status(), "structure", rej.body_text()),
    };

    if body.channel.channel_type != "rest-hook" {
        return fhir_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Only channel.type = \"rest-hook\" is supported",
        );
    }
    if let Err(diag) = parse_subscription_criteria(&body.criteria) {
        return fhir_outcome_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid", diag);
    }
    let ep = body.channel.endpoint.as_str();
    if !ep.starts_with("http://") && !ep.starts_with("https://") {
        return fhir_error(StatusCode::UNPROCESSABLE_ENTITY, "channel.endpoint must be an http/https URL");
    }

    let scheme = if state.gateway.cfg.dicomweb_tls { "https" } else { "http" };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());

    // Conditional create (FHIR R4 §3.1.0.7.1): If-None-Exist carries search
    // params; 1 match → return it (200), >1 → 412, 0 → fall through to create.
    // Check and insert are not atomic — two concurrent conditional creates can
    // both insert, like on any FHIR server without a uniqueness constraint.
    if let Some(inx) = headers.get("If-None-Exist").and_then(|v| v.to_str().ok()) {
        let pairs = match parse_subscription_search(inx) {
            Ok(p) => p,
            Err(diag) => return fhir_outcome_error(StatusCode::BAD_REQUEST, "invalid", diag),
        };
        let rows = match tokio::task::block_in_place(|| store.list_subscriptions()) {
            Ok(r) => r,
            Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        let mut matches = rows.iter().filter(|r| subscription_matches_search(r, &pairs));
        if let Some(existing) = matches.next() {
            if matches.next().is_some() {
                return fhir_outcome_error(
                    StatusCode::PRECONDITION_FAILED,
                    "multiple-matches",
                    format!("If-None-Exist \"{inx}\" matches multiple Subscriptions"),
                );
            }
            let location = created_location(scheme, host, original_uri.path(), &existing.id);
            return (
                StatusCode::OK,
                [(header::CONTENT_TYPE, FHIR_JSON_TYPE), (header::LOCATION, location.as_str())],
                Json(row_to_subscription(existing)),
            )
                .into_response();
        }
    }

    let id = uuid::Uuid::new_v4().to_string();
    let row = subscription_to_row(&body, &id);
    let result = tokio::task::block_in_place(|| store.insert_subscription(&row));
    if let Err(e) = result {
        return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let mut sub = row_to_subscription(&row);
    sub.id = Some(id.clone());
    let location = created_location(scheme, host, original_uri.path(), &id);
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, FHIR_JSON_TYPE), (header::LOCATION, location.as_str())],
        Json(sub),
    )
        .into_response()
}

pub async fn read_subscription(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    match tokio::task::block_in_place(|| store.get_subscription(&id)) {
        Ok(Some(row)) => fhir_json(row_to_subscription(&row)),
        Ok(None) => fhir_error(StatusCode::NOT_FOUND, format!("Subscription/{id} not found")),
        Err(e) => fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn list_subscriptions(
    State(state): State<Arc<AppState>>,
    OriginalUri(original_uri): OriginalUri,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    // No query string → list everything; otherwise filter with the same
    // matcher used by conditional create.
    let pairs = match query.as_deref().filter(|q| !q.is_empty()) {
        None => vec![],
        Some(q) => match parse_subscription_search(q) {
            Ok(p) => p,
            Err(diag) => return fhir_outcome_error(StatusCode::BAD_REQUEST, "invalid", diag),
        },
    };

    let rows = match tokio::task::block_in_place(|| store.list_subscriptions()) {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let scheme = if state.gateway.cfg.dicomweb_tls { "https" } else { "http" };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let matches: Vec<&SubscriptionRow> = rows
        .iter()
        .filter(|row| subscription_matches_search(row, &pairs))
        .collect();
    // Per FHIR, Bundle.total is the full match count even when `_count`
    // truncates the returned page.
    let total = matches.len() as u32;
    let limit = search_count_limit(&pairs).unwrap_or(usize::MAX);
    let bundle = Bundle {
        resource_type: "Bundle".into(),
        bundle_type: "searchset".into(),
        total,
        entry: matches
            .into_iter()
            .take(limit)
            .filter_map(|row| {
                let resource = serde_json::to_value(row_to_subscription(row)).ok()?;
                Some(BundleEntry {
                    full_url: Some(created_location(scheme, host, original_uri.path(), &row.id)),
                    resource,
                    search: Some(BundleEntrySearch { mode: "match".into() }),
                })
            })
            .collect(),
    };
    fhir_json(bundle)
}

pub async fn delete_subscription(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    match tokio::task::block_in_place(|| store.delete_subscription(&id)) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => fhir_error(StatusCode::NOT_FOUND, format!("Subscription/{id} not found")),
        Err(e) => fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ── Delivery task ─────────────────────────────────────────────────────────────

pub fn start_subscription_delivery_task(
    state: Arc<AppState>,
    mut rx: tokio::sync::broadcast::Receiver<SubscriptionEvent>,
) {
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        loop {
            let event = match rx.recv().await {
                Ok(e) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(skipped = n, "FHIR subscription delivery task lagged; events dropped");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };

            let store = match state.backend.as_ref() {
                Backend::LocalArchive(s) => Arc::clone(s),
                _ => continue,
            };
            let endpoint_url = state.fhir_dicomweb_endpoint.clone();

            debug!(
                study_uid = %event.study_uid,
                series_uid = %event.series_uid,
                sop_uid = %event.sop_uid,
                "Subscription delivery: handling SubscriptionEvent"
            );

            let result = tokio::task::block_in_place(|| {
                process_event(&store, &event, endpoint_url.as_deref())
            });

            let deliveries = match result {
                Ok(d) => d,
                Err(e) => {
                    error!(err = ?e, "Failed to build subscription notifications");
                    continue;
                }
            };

            if deliveries.is_empty() {
                debug!(
                    study_uid = %event.study_uid,
                    "Subscription delivery: no matching subscriptions for this event"
                );
            }
            for (sub_id, headers, endpoint, bundle) in deliveries {
                deliver(&client, &store, &sub_id, &headers, &endpoint, bundle).await;
            }
        }
    });
}

/// Build the list of (sub_id, headers, endpoint, bundle) to deliver for one event.
/// Called inside block_in_place.
fn process_event(
    store: &crate::archive::ArchiveStore,
    event: &SubscriptionEvent,
    endpoint_url: Option<&str>,
) -> anyhow::Result<PendingDeliveries> {
    // Fetch study row to get patient_id
    let study_filters = CfindFilters {
        study_instance_uid: Some(event.study_uid.clone()),
        ..Default::default()
    };
    let studies = store.find_studies(&study_filters)?;
    let study_row = match studies.into_iter().next() {
        Some(r) => r,
        None => return Ok(vec![]),
    };
    let patient_id_str = patient_fhir_id(study_row.patient_id.as_deref());
    let raw_patient_id = study_row.patient_id.clone().unwrap_or_default();

    let subs = store.list_subscriptions()?;
    debug!(
        count = subs.len(),
        study_uid = %event.study_uid,
        patient_id = %patient_id_str,
        "Subscription delivery: evaluating subscriptions"
    );
    let mut deliveries = Vec::new();

    for sub in &subs {
        if sub.status == "off" {
            debug!(sub_id = %sub.id, "Subscription delivery: skipped (status=off)");
            continue;
        }

        // Activate requested subscriptions
        if sub.status == "requested" {
            let _ = store.update_subscription_status(&sub.id, "active", None);
        }

        if !matches_criteria(&sub.criteria, &event.study_uid, &patient_id_str, &raw_patient_id) {
            debug!(
                sub_id = %sub.id,
                criteria = %sub.criteria,
                "Subscription delivery: criteria did not match"
            );
            continue;
        }

        // No channel.payload → notify with an empty body (FHIR R4 §4.3.7.1);
        // skip building the bundle entirely.
        if sub.payload_type.is_empty() {
            let headers: Vec<String> = serde_json::from_str(&sub.headers).unwrap_or_default();
            deliveries.push((sub.id.clone(), headers, sub.endpoint.clone(), None));
            continue;
        }

        let resource_type = sub.criteria.split('?').next().unwrap_or("ImagingStudy");
        let bundle = if resource_type == "Patient" {
            let resource_value = serde_json::to_value(study_row_to_patient(&study_row))
                .unwrap_or(serde_json::Value::Null);
            HistoryBundle::for_resource("Patient", &patient_id_str, resource_value)
        } else {
            let series_filters = CfindFilters {
                study_instance_uid: Some(event.study_uid.clone()),
                ..Default::default()
            };
            let series_rows = store.find_series(&series_filters).unwrap_or_default();
            let series: Vec<_> = series_rows.iter().map(series_row_to_summary).collect();
            let imaging_study = study_row_to_imaging_study(&study_row, series, endpoint_url);
            let resource_value = serde_json::to_value(imaging_study).unwrap_or(serde_json::Value::Null);
            HistoryBundle::for_resource("ImagingStudy", &event.study_uid, resource_value)
        };

        let headers: Vec<String> = serde_json::from_str(&sub.headers).unwrap_or_default();
        deliveries.push((sub.id.clone(), headers, sub.endpoint.clone(), Some(bundle)));
    }

    Ok(deliveries)
}

async fn deliver(
    client: &reqwest::Client,
    store: &crate::archive::ArchiveStore,
    sub_id: &str,
    extra_headers: &[String],
    endpoint: &str,
    bundle: Option<HistoryBundle>,
) {
    let mut req = client.post(endpoint);
    if bundle.is_some() {
        req = req.header(reqwest::header::CONTENT_TYPE, "application/fhir+json");
    }

    for h in extra_headers {
        if let Some((name, value)) = h.split_once(':') {
            req = req.header(name.trim(), value.trim());
        }
    }

    debug!(sub_id, endpoint, "Subscription delivery: POSTing notification");
    let result = match &bundle {
        Some(b) => req.json(b).send().await,
        None => req.send().await,
    };
    match result {
        Ok(resp) if resp.status().is_success() => {
            info!(sub_id, endpoint, status = %resp.status(), "Subscription delivery succeeded");
        }
        Ok(resp) => {
            let msg = format!("HTTP {}", resp.status());
            error!(sub_id, endpoint, status = %resp.status(), "Subscription delivery failed");
            let _ = tokio::task::block_in_place(|| {
                store.update_subscription_status(sub_id, "error", Some(&msg))
            });
        }
        Err(e) => {
            let msg = e.to_string();
            error!(sub_id, endpoint, err = ?e, "Subscription delivery error");
            let _ = tokio::task::block_in_place(|| {
                store.update_subscription_status(sub_id, "error", Some(&msg))
            });
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::ArchiveStore;
    use crate::tui::state::{GatewayConfig, GatewayState};
    use axum::body::to_bytes;
    use tempfile::TempDir;

    // ── parse_subscription_criteria (pure validator) ─────────────────────────

    // ── matches_criteria (event matching) ────────────────────────────────────

    #[test]
    fn matches_criteria_empty_query_matches_imaging_study() {
        // "ImagingStudy?" must match any study/patient — empty query has no
        // constraints. Regression for the validator-tightening interaction:
        // create_subscription now requires "?", so this is the form clients
        // send when they want "all ImagingStudy changes".
        assert!(matches_criteria("ImagingStudy?", "1.2.3", "P001", "P001"));
    }

    #[test]
    fn matches_criteria_empty_query_matches_patient_when_patient_id_present() {
        assert!(matches_criteria("Patient?", "1.2.3", "P001", "P001"));
    }

    #[test]
    fn matches_criteria_empty_query_patient_rejects_empty_id() {
        // Patient criteria implicitly requires patient_id to be non-empty.
        assert!(!matches_criteria("Patient?", "1.2.3", "", ""));
    }

    #[test]
    fn matches_criteria_imaging_study_id_filter() {
        assert!(matches_criteria("ImagingStudy?_id=1.2.3", "1.2.3", "P001", "P001"));
        assert!(!matches_criteria("ImagingStudy?_id=9.9.9", "1.2.3", "P001", "P001"));
    }

    #[test]
    fn matches_criteria_trailing_ampersand_tolerated() {
        // A stray trailing `&` produces an empty pair after split. It must not
        // poison the match.
        assert!(matches_criteria("ImagingStudy?_id=1.2.3&", "1.2.3", "P001", "P001"));
    }

    // ── subscription search (If-None-Exist / GET query) ─────────────────────

    fn search_row(criteria: &str, endpoint: &str) -> SubscriptionRow {
        SubscriptionRow {
            id: "sub-1".into(),
            status: "requested".into(),
            criteria: criteria.into(),
            reason: "t".into(),
            endpoint: endpoint.into(),
            payload_type: "application/fhir+json".into(),
            headers: "[]".into(),
            created_at: 0,
            error_message: None,
        }
    }

    #[test]
    fn search_percent_encoded_criteria_decodes_and_matches() {
        // criteria values contain `?`, `=`, `/` — clients must escape them,
        // and matching happens on the decoded form.
        let pairs = parse_subscription_search(
            "criteria=ImagingStudy%3Fpatient%3DPatient%2FP001&url=http%3A%2F%2Fh%2Fhook",
        )
        .unwrap();
        let row = search_row("ImagingStudy?patient=Patient/P001", "http://h/hook");
        assert!(subscription_matches_search(&row, &pairs));
        assert!(!subscription_matches_search(
            &search_row("ImagingStudy?", "http://h/hook"),
            &pairs
        ));
    }

    #[test]
    fn search_all_pairs_must_match() {
        let pairs = parse_subscription_search("criteria=Patient%3F&status=active").unwrap();
        let row = search_row("Patient?", "http://h/hook"); // status = requested
        assert!(!subscription_matches_search(&row, &pairs));
    }

    #[test]
    fn search_rejects_unsupported_param() {
        let err = parse_subscription_search("criteria=Patient%3F&owner=me").unwrap_err();
        assert!(err.contains("owner"), "diagnostic should name the param, got: {err}");
    }

    #[test]
    fn search_rejects_empty_query() {
        // An empty If-None-Exist would match every subscription — refuse it.
        assert!(parse_subscription_search("").is_err());
    }

    #[test]
    fn matches_criteria_imaging_study_identifier_token_forms() {
        // The client subscribes per-study with identifier=urn:dicom:uid|<uid>;
        // urn:oid:<uid> and the bare uid must work too.
        for form in [
            "ImagingStudy?identifier=urn:dicom:uid|1.2.3",
            "ImagingStudy?identifier=urn:oid:1.2.3",
            "ImagingStudy?identifier=urn:dicom:uid|urn:oid:1.2.3",
            "ImagingStudy?identifier=1.2.3",
        ] {
            assert!(matches_criteria(form, "1.2.3", "P001", "P001"), "should match: {form}");
            assert!(!matches_criteria(form, "9.9.9", "P001", "P001"), "should not match: {form}");
        }
    }

    #[test]
    fn matches_criteria_patient_identifier_uses_raw_dicom_id() {
        // PatientID "P 001" sanitizes to FHIR id "P-001". identifier tokens
        // carry the RAW value, so they must match against it.
        let crit = "Patient?identifier=P 001";
        assert!(matches_criteria(crit, "1.2.3", "P-001", "P 001"));
        assert!(!matches_criteria(crit, "1.2.3", "P-001", "P-001"));
        // system|value form
        assert!(matches_criteria(
            "Patient?identifier=urn:dicom:patient-id|P 001",
            "1.2.3",
            "P-001",
            "P 001"
        ));
    }

    #[test]
    fn criteria_validator_rejects_unsupported_query_param() {
        // A criteria the matcher can't evaluate must fail at create, not be
        // stored and silently never fire.
        let err = parse_subscription_criteria("ImagingStudy?modality=CT").unwrap_err();
        assert!(err.contains("modality"), "diagnostic should name the param, got: {err}");
        let err = parse_subscription_criteria("Patient?name=X").unwrap_err();
        assert!(err.contains("name"));
    }

    #[test]
    fn criteria_validator_accepts_identifier_param() {
        assert!(parse_subscription_criteria("Patient?identifier=P001").is_ok());
        assert!(
            parse_subscription_criteria("ImagingStudy?identifier=urn:dicom:uid|1.2.3").is_ok()
        );
    }

    #[test]
    fn criteria_validator_rejects_bare_resource_name() {
        let err = parse_subscription_criteria("Patient").unwrap_err();
        assert!(
            err.contains("must be in the form"),
            "diagnostic should mention required form, got: {err}"
        );
    }

    #[test]
    fn criteria_validator_rejects_bare_imaging_study() {
        let err = parse_subscription_criteria("ImagingStudy").unwrap_err();
        assert!(err.contains("must be in the form"));
    }

    #[test]
    fn criteria_validator_accepts_resource_with_empty_params() {
        assert_eq!(parse_subscription_criteria("Patient?").unwrap(), "Patient");
        assert_eq!(parse_subscription_criteria("ImagingStudy?").unwrap(), "ImagingStudy");
    }

    #[test]
    fn criteria_validator_accepts_resource_with_params() {
        assert_eq!(
            parse_subscription_criteria("Patient?_id=P001").unwrap(),
            "Patient"
        );
        assert_eq!(
            parse_subscription_criteria("ImagingStudy?patient=Patient/P001").unwrap(),
            "ImagingStudy"
        );
    }

    #[test]
    fn criteria_validator_rejects_unsupported_resource_type() {
        let err = parse_subscription_criteria("Foo?").unwrap_err();
        assert!(
            err.contains("unsupported resource type") && err.contains("Foo"),
            "diagnostic should name the unsupported type, got: {err}"
        );
    }

    #[test]
    fn criteria_validator_rejects_non_alpha_prefix() {
        // Missing resource type before the `?`.
        assert!(parse_subscription_criteria("?_id=x").is_err());
        // Whitespace / punctuation in the prefix.
        assert!(parse_subscription_criteria("Patient X?").is_err());
        assert!(parse_subscription_criteria("123?").is_err());
    }

    // ── HTTP handler integration ─────────────────────────────────────────────

    fn test_state() -> (Arc<AppState>, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = ArchiveStore::open(dir.path().to_path_buf()).unwrap();
        let backend = Backend::LocalArchive(Arc::new(store));
        let gateway = GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        });
        let state = Arc::new(AppState::new(backend, gateway, None, 3600));
        (state, dir)
    }

    fn sub_with_criteria(criteria: &str) -> Subscription {
        Subscription {
            resource_type: "Subscription".into(),
            id: None,
            status: "requested".into(),
            reason: "test".into(),
            criteria: criteria.into(),
            channel: super::super::types::SubscriptionChannel {
                channel_type: "rest-hook".into(),
                endpoint: "http://example.com/hook".into(),
                payload: Some("application/fhir+json".into()),
                header: vec![],
            },
        }
    }

    /// Invoke the create handler the way the router would for
    /// `POST /fhir/Subscription` with no Host header.
    async fn post_subscription(state: Arc<AppState>, sub: Subscription) -> Response {
        create_subscription(
            State(state),
            OriginalUri("/fhir/Subscription".parse().unwrap()),
            HeaderMap::new(),
            Ok(Json(sub)),
        )
        .await
    }

    async fn response_body_json(resp: Response) -> serde_json::Value {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).expect("body should be JSON")
    }

    fn expect_form_diagnostic(body: &serde_json::Value) {
        assert_eq!(body["resourceType"], "OperationOutcome");
        let diag = body["issue"][0]["diagnostics"]
            .as_str()
            .expect("OperationOutcome.issue[0].diagnostics should be a string");
        // HAPI-compatible wording — clients may match on this substring.
        assert!(
            diag.contains(r#"Subscription.criteria must be in the form "{Resource Type}?[params]""#),
            "diagnostic did not match HAPI form, got: {diag}",
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_rejects_bare_patient_criteria() {
        let (state, _dir) = test_state();
        let resp = post_subscription(state, sub_with_criteria("Patient")).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response_body_json(resp).await;
        expect_form_diagnostic(&body);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_rejects_bare_imaging_study_criteria() {
        let (state, _dir) = test_state();
        let resp = post_subscription(state, sub_with_criteria("ImagingStudy")).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response_body_json(resp).await;
        expect_form_diagnostic(&body);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_accepts_patient_with_empty_params() {
        let (state, _dir) = test_state();
        let resp = post_subscription(state, sub_with_criteria("Patient?")).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_activates_subscription_immediately() {
        // Clients poll for status "active" before trusting the subscription;
        // it must not sit at "requested" until the next ingest event.
        let (state, _dir) = test_state();
        let resp = post_subscription(state, sub_with_criteria("Patient?")).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = response_body_json(resp).await;
        assert_eq!(body["status"], "active");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_accepts_patient_with_id_param() {
        let (state, _dir) = test_state();
        let resp =
            post_subscription(state, sub_with_criteria("Patient?_id=P001")).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_rejects_unsupported_resource_type() {
        let (state, _dir) = test_state();
        let resp = post_subscription(state, sub_with_criteria("Foo?")).await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response_body_json(resp).await;
        assert_eq!(body["resourceType"], "OperationOutcome");
        let diag = body["issue"][0]["diagnostics"].as_str().unwrap();
        assert!(
            diag.contains("unsupported resource type") && diag.contains("Foo"),
            "diagnostic should name the unsupported type, got: {diag}",
        );
    }
}
