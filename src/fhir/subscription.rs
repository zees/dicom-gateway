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
//! FHIR R4 Subscription resource: CRUD handlers and REST-hook delivery task.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use tracing::{error, warn};

use crate::{
    app_state::AppState,
    archive::store::{CfindFilters, SubscriptionRow},
    backend::Backend,
    tui::state::SubscriptionEvent,
};
use super::{
    mapping::{patient_fhir_id, series_row_to_summary, study_row_to_imaging_study, study_row_to_patient},
    types::{Bundle, BundleEntry, BundleEntrySearch, HistoryBundle, Subscription},
};

/// (subscription_id, forwarded_headers, endpoint_url, notification_bundle)
type PendingDeliveries = Vec<(String, Vec<String>, String, HistoryBundle)>;

const FHIR_JSON_TYPE: &str = "application/fhir+json";

fn fhir_json<T: serde::Serialize>(value: T) -> Response {
    ([(header::CONTENT_TYPE, FHIR_JSON_TYPE)], Json(value)).into_response()
}

fn fhir_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, [(header::CONTENT_TYPE, FHIR_JSON_TYPE)], msg.into()).into_response()
}

// ── Helpers ───────────────────────────────────────────────────────────────────

#[allow(clippy::result_large_err)]
fn require_archive(state: &AppState) -> Result<Arc<crate::archive::store::ArchiveStore>, Response> {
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
        status: "requested".to_string(),
        criteria: sub.criteria.clone(),
        reason: sub.reason.clone(),
        endpoint: sub.channel.endpoint.clone(),
        payload_type: sub.channel.payload.clone(),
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
            payload: row.payload_type.clone(),
            header,
        },
    }
}

// ── Criteria matching ─────────────────────────────────────────────────────────

/// Returns true when `criteria` matches the given study/patient.
pub fn matches_criteria(criteria: &str, study_uid: &str, patient_id: &str) -> bool {
    let (resource_type, query) = match criteria.split_once('?') {
        Some((rt, q)) => (rt, Some(q)),
        None => (criteria, None),
    };

    match resource_type.trim() {
        "ImagingStudy" => {
            let Some(q) = query else { return true };
            for pair in q.split('&') {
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
                    _ => return false,
                }
            }
            true
        }
        "Patient" => {
            let Some(q) = query else { return !patient_id.is_empty() };
            for pair in q.split('&') {
                let Some((key, val)) = pair.split_once('=') else { return false };
                match key.trim() {
                    "_id" => {
                        if patient_id != val.trim() {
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

// ── HTTP handlers ─────────────────────────────────────────────────────────────

pub async fn create_subscription(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Subscription>,
) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    if body.channel.channel_type != "rest-hook" {
        return fhir_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Only channel.type = \"rest-hook\" is supported",
        );
    }
    let resource_prefix = body.criteria.split('?').next().unwrap_or("");
    if resource_prefix != "Patient" && resource_prefix != "ImagingStudy" {
        return fhir_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "criteria must start with \"Patient\" or \"ImagingStudy\"",
        );
    }
    let ep = body.channel.endpoint.as_str();
    if !ep.starts_with("http://") && !ep.starts_with("https://") {
        return fhir_error(StatusCode::UNPROCESSABLE_ENTITY, "channel.endpoint must be an http/https URL");
    }

    let id = uuid::Uuid::new_v4().to_string();
    let row = subscription_to_row(&body, &id);
    let result = tokio::task::block_in_place(|| store.insert_subscription(&row));
    if let Err(e) = result {
        return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let mut sub = row_to_subscription(&row);
    sub.id = Some(id.clone());
    (
        StatusCode::CREATED,
        [(header::CONTENT_TYPE, FHIR_JSON_TYPE), (header::LOCATION, &format!("/fhir/Subscription/{id}") as &str)],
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

pub async fn list_subscriptions(State(state): State<Arc<AppState>>) -> Response {
    let store = match require_archive(&state) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let rows = match tokio::task::block_in_place(|| store.list_subscriptions()) {
        Ok(r) => r,
        Err(e) => return fhir_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let entries: Vec<serde_json::Value> = rows
        .iter()
        .filter_map(|row| serde_json::to_value(row_to_subscription(row)).ok())
        .collect();
    let total = entries.len() as u32;
    let bundle = Bundle {
        resource_type: "Bundle".into(),
        bundle_type: "searchset".into(),
        total,
        entry: entries
            .into_iter()
            .map(|r| BundleEntry {
                resource: r,
                search: Some(BundleEntrySearch { mode: "match".into() }),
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

            let result = tokio::task::block_in_place(|| {
                process_event(&store, &event, endpoint_url.as_deref())
            });

            let deliveries = match result {
                Ok(d) => d,
                Err(e) => {
                    error!(err = %e, "Failed to build subscription notifications");
                    continue;
                }
            };

            for (sub_id, headers, endpoint, bundle) in deliveries {
                deliver(&client, &store, &sub_id, &headers, &endpoint, bundle).await;
            }
        }
    });
}

/// Build the list of (sub_id, headers, endpoint, bundle) to deliver for one event.
/// Called inside block_in_place.
fn process_event(
    store: &crate::archive::store::ArchiveStore,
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

    let subs = store.list_subscriptions()?;
    let mut deliveries = Vec::new();

    for sub in &subs {
        if sub.status == "off" {
            continue;
        }

        // Activate requested subscriptions
        if sub.status == "requested" {
            let _ = store.update_subscription_status(&sub.id, "active", None);
        }

        if !matches_criteria(&sub.criteria, &event.study_uid, &patient_id_str) {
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
        deliveries.push((sub.id.clone(), headers, sub.endpoint.clone(), bundle));
    }

    Ok(deliveries)
}

async fn deliver(
    client: &reqwest::Client,
    store: &crate::archive::store::ArchiveStore,
    sub_id: &str,
    extra_headers: &[String],
    endpoint: &str,
    bundle: HistoryBundle,
) {
    let mut req = client
        .post(endpoint)
        .header(reqwest::header::CONTENT_TYPE, "application/fhir+json");

    for h in extra_headers {
        if let Some((name, value)) = h.split_once(':') {
            req = req.header(name.trim(), value.trim());
        }
    }

    let result = req.json(&bundle).send().await;
    match result {
        Ok(resp) if resp.status().is_success() => {}
        Ok(resp) => {
            let msg = format!("HTTP {}", resp.status());
            error!(sub_id, endpoint, status = %resp.status(), "Subscription delivery failed");
            let _ = tokio::task::block_in_place(|| {
                store.update_subscription_status(sub_id, "error", Some(&msg))
            });
        }
        Err(e) => {
            let msg = e.to_string();
            error!(sub_id, endpoint, err = %e, "Subscription delivery error");
            let _ = tokio::task::block_in_place(|| {
                store.update_subscription_status(sub_id, "error", Some(&msg))
            });
        }
    }
}
