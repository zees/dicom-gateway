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
//! Push newly-stored DICOM instances to an external FHIR R4 server.
//!
//! Triggered by the same `SubscriptionEvent` broadcast used for FHIR frontend
//! subscriptions. Mutually exclusive with `[frontend.fhir]` at config level.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::{
    app_state::AppState,
    archive::store::CfindFilters,
    backend::{tls, Backend},
    config::{FhirConfig, FhirOAuthConfig},
    tui::state::SubscriptionEvent,
};
use super::{
    mapping::{
        patient_fhir_id, series_row_to_imaging_series, study_row_to_patient,
        study_row_to_imaging_study, instance_row_to_imaging_instance,
    },
    types::ImagingStudy,
};

fn urlencoded(s: &str) -> String {
    s.chars().flat_map(|c| {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            vec![c]
        } else {
            format!("%{:02X}", c as u32).chars().collect::<Vec<_>>()
        }
    }).collect()
}

// ── Token cache ───────────────────────────────────────────────────────────────

struct CachedToken {
    token: String,
    expires_at: Instant,
}

// Refresh this many seconds before actual expiry to avoid races.
const EXPIRY_MARGIN: Duration = Duration::from_secs(30);

// ── Push client ───────────────────────────────────────────────────────────────

struct FhirPushClient {
    endpoint: String,
    oauth: Option<FhirOAuthConfig>,
    http: reqwest::Client,
    token_cache: Mutex<Option<CachedToken>>,
}

impl FhirPushClient {
    fn new(cfg: &FhirConfig) -> Self {
        // Collect all CA cert paths the push client needs to trust: FHIR
        // endpoint + (optional) OAuth token endpoint. The pinning verifier
        // accepts any matching cert in the chain, so unioning is safe even
        // when both files contain distinct self-signed CAs.
        let mut ca_paths: Vec<&std::path::Path> = Vec::new();
        if let Some(p) = cfg.tls_ca_cert.as_deref() {
            ca_paths.push(p);
        }
        if let Some(p) = cfg.oauth.as_ref().and_then(|o| o.tls_ca_cert.as_deref()) {
            ca_paths.push(p);
        }

        let http = match tls::build_reqwest_client_multi_pin(&ca_paths, None, None) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    err = %e,
                    "FHIR push: pinned TLS client build failed; falling back to default reqwest \
                    client (system roots only)"
                );
                reqwest::Client::new()
            }
        };

        Self {
            endpoint: cfg.endpoint.clone().unwrap_or_default(),
            oauth: cfg.oauth.clone(),
            http,
            token_cache: Mutex::new(None),
        }
    }

    /// Returns `None` when OAuth is not configured.
    async fn get_token(&self) -> Result<Option<String>> {
        let oauth = match &self.oauth {
            Some(o) => o,
            None => return Ok(None),
        };

        let mut cache = self.token_cache.lock().await;
        if let Some(ref t) = *cache
            && t.expires_at > Instant::now() + EXPIRY_MARGIN {
            return Ok(Some(t.token.clone()));
        }

        let body = format!(
            "grant_type=client_credentials&client_id={}&client_secret={}",
            urlencoded(&oauth.client_id),
            urlencoded(&oauth.client_secret),
        );
        let resp = self.http
            .post(&oauth.token_endpoint)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .context("OAuth token request failed")?;

        if !resp.status().is_success() {
            return Err(anyhow!("OAuth server returned {}", resp.status()));
        }

        let body: Value = resp.json().await.context("OAuth response is not JSON")?;
        let token = body["access_token"]
            .as_str()
            .ok_or_else(|| anyhow!("OAuth response missing access_token"))?
            .to_string();
        let expires_in = body["expires_in"].as_u64().unwrap_or(300);
        let expires_at = Instant::now() + Duration::from_secs(expires_in);

        info!(endpoint = %oauth.token_endpoint, expires_in, "OAuth token refreshed");
        *cache = Some(CachedToken { token: token.clone(), expires_at });
        Ok(Some(token))
    }

    fn auth_header(token: Option<&str>) -> Option<(&'static str, String)> {
        token.map(|t| ("Authorization", format!("Bearer {t}")))
    }

    fn base_url(&self) -> &str {
        self.endpoint.trim_end_matches('/')
    }

    /// Query FHIR server for Patient by DICOM patient ID.
    /// Returns the server-assigned FHIR `id` if found, otherwise POSTs to create it.
    async fn ensure_patient(
        &self,
        patient_json: &Value,
        token: Option<&str>,
    ) -> Result<String> {
        let patient_id = patient_json["identifier"]
            .as_array()
            .and_then(|arr| {
                arr.iter().find(|id| {
                    id["system"].as_str() == Some("urn:dicom:patient-id")
                })
            })
            .and_then(|id| id["value"].as_str())
            .unwrap_or("");

        let url = format!(
            "{}/Patient?identifier=urn:dicom:patient-id|{}",
            self.base_url(), patient_id
        );
        let mut req = self.http.get(&url);
        if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

        let resp = req.send().await.context("GET Patient failed")?;
        if !resp.status().is_success() {
            return Err(anyhow!("GET Patient returned {}", resp.status()));
        }

        let bundle: Value = resp.json().await.context("Patient search response not JSON")?;
        if bundle["total"].as_u64().unwrap_or(0) > 0 {
            let id = bundle["entry"][0]["resource"]["id"]
                .as_str()
                .ok_or_else(|| anyhow!("Patient entry missing id"))?
                .to_string();
            return Ok(id);
        }

        // Not found — create it
        let url = format!("{}/Patient", self.base_url());
        let mut req = self.http.post(&url)
            .header(CONTENT_TYPE, "application/fhir+json")
            .json(patient_json);
        if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

        let resp = req.send().await.context("POST Patient failed")?;
        if !resp.status().is_success() {
            return Err(anyhow!("POST Patient returned {}", resp.status()));
        }

        let created: Value = resp.json().await.context("POST Patient response not JSON")?;
        created["id"]
            .as_str()
            .ok_or_else(|| anyhow!("POST Patient response missing id"))
            .map(str::to_string)
    }

    /// Push ImagingStudy to the FHIR server.
    /// Creates if not found; merges new series into the existing resource if found.
    async fn push_imaging_study(
        &self,
        study: &ImagingStudy,
        patient_server_id: &str,
        token: Option<&str>,
    ) -> Result<()> {
        let mut study_json = serde_json::to_value(study).context("serialize ImagingStudy")?;
        // Rewrite subject reference to use the FHIR-server-assigned Patient id
        study_json["subject"]["reference"] = Value::String(
            format!("Patient/{patient_server_id}")
        );

        let study_uid = study.identifier.iter()
            .find(|id| id.system.as_deref() == Some("urn:dicom:uid"))
            .and_then(|id| id.value.as_deref())
            .and_then(|v| v.strip_prefix("urn:oid:"))
            .unwrap_or(&study.id);

        let search_url = format!(
            "{}/ImagingStudy?identifier=urn:oid:{}",
            self.base_url(), study_uid
        );
        let mut req = self.http.get(&search_url);
        if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

        let resp = req.send().await.context("GET ImagingStudy failed")?;
        if !resp.status().is_success() {
            return Err(anyhow!("GET ImagingStudy returned {}", resp.status()));
        }

        let bundle: Value = resp.json().await.context("ImagingStudy search response not JSON")?;

        if bundle["total"].as_u64().unwrap_or(0) == 0 {
            // Create
            let url = format!("{}/ImagingStudy", self.base_url());
            let mut req = self.http.post(&url)
                .header(CONTENT_TYPE, "application/fhir+json")
                .json(&study_json);
            if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

            let resp = req.send().await.context("POST ImagingStudy failed")?;
            if !resp.status().is_success() {
                return Err(anyhow!("POST ImagingStudy returned {}", resp.status()));
            }
            info!(study_uid, "ImagingStudy created on FHIR server");
        } else {
            // Merge and PUT
            let remote = bundle["entry"][0]["resource"].clone();
            let remote_id = remote["id"]
                .as_str()
                .ok_or_else(|| anyhow!("Remote ImagingStudy missing id"))?
                .to_string();

            let merged = merge_series(remote, &study_json);

            let url = format!("{}/ImagingStudy/{remote_id}", self.base_url());
            let mut req = self.http.put(&url)
                .header(CONTENT_TYPE, "application/fhir+json")
                .json(&merged);
            if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

            let resp = req.send().await.context("PUT ImagingStudy failed")?;
            if !resp.status().is_success() {
                return Err(anyhow!("PUT ImagingStudy returned {}", resp.status()));
            }
            info!(study_uid, remote_id, "ImagingStudy updated on FHIR server");
        }

        Ok(())
    }
}

/// Append any series from `local` that are not already present in `remote`.
/// Returns the merged remote value.
fn merge_series(mut remote: Value, local: &Value) -> Value {
    let existing_uids: std::collections::HashSet<String> = remote["series"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s["uid"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let local_series = local["series"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    let new_series: Vec<Value> = local_series
        .into_iter()
        .filter(|s| {
            s["uid"].as_str().is_none_or(|uid| !existing_uids.contains(uid))
        })
        .collect();

    if new_series.is_empty() {
        return remote;
    }

    match remote["series"].as_array_mut() {
        Some(a) => { a.extend(new_series); }
        None => { remote["series"] = Value::Array(new_series); }
    }

    // Update numberOfSeries
    let count = remote["series"].as_array().map(|a| a.len()).unwrap_or(0);
    remote["numberOfSeries"] = Value::Number(count.into());

    remote
}

// ── Background task ───────────────────────────────────────────────────────────

pub fn start_fhir_backend_push_task(
    config: FhirConfig,
    state: Arc<AppState>,
    mut rx: tokio::sync::broadcast::Receiver<SubscriptionEvent>,
) {
    let client = Arc::new(FhirPushClient::new(&config));
    tokio::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(e) => e,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    warn!(skipped = n, "FHIR backend push task lagged; events dropped");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };

            let store = match state.backend.as_ref() {
                Backend::LocalArchive(s) => Arc::clone(s),
                _ => continue,
            };

            // Load full study + series + instances from archive (blocking)
            let load_result = tokio::task::block_in_place(|| {
                let filters = CfindFilters {
                    study_instance_uid: Some(event.study_uid.clone()),
                    ..Default::default()
                };
                let studies = store.find_studies(&filters)?;
                let study_row = studies.into_iter().next()
                    .ok_or_else(|| anyhow!("Study not found in archive: {}", event.study_uid))?;

                let series_filters = CfindFilters {
                    study_instance_uid: Some(event.study_uid.clone()),
                    ..Default::default()
                };
                let series_rows = store.find_series(&series_filters)?;

                let mut series = Vec::new();
                for sr in &series_rows {
                    let inst_filters = CfindFilters {
                        series_instance_uid: Some(sr.series_instance_uid.clone()),
                        ..Default::default()
                    };
                    let inst_rows = store.find_instances(&inst_filters)?;
                    let instances: Vec<_> = inst_rows.iter()
                        .map(instance_row_to_imaging_instance)
                        .collect();
                    series.push(series_row_to_imaging_series(sr, instances));
                }

                let patient = study_row_to_patient(&study_row);
                let imaging_study = study_row_to_imaging_study(&study_row, series, None);
                Ok::<_, anyhow::Error>((patient, imaging_study))
            });

            let (patient, imaging_study) = match load_result {
                Ok(r) => r,
                Err(e) => {
                    error!(study_uid = %event.study_uid, err = %e, "FHIR backend push: archive load failed");
                    continue;
                }
            };

            let client = Arc::clone(&client);
            let patient_json = match serde_json::to_value(&patient) {
                Ok(v) => v,
                Err(e) => { error!(err = %e, "FHIR backend push: serialize Patient"); continue; }
            };

            // Run async FHIR operations
            let token = match client.get_token().await {
                Ok(t) => t,
                Err(e) => {
                    error!(err = %e, "FHIR backend push: OAuth failed");
                    continue; // best-effort: skip this event
                }
            };
            let token_ref = token.as_deref();

            let patient_server_id = match client.ensure_patient(&patient_json, token_ref).await {
                Ok(id) => id,
                Err(e) => {
                    // Fall back to local FHIR id so ImagingStudy.subject has some value
                    let fallback = patient_fhir_id(patient.id.as_str().into());
                    warn!(err = %e, fallback_id = %fallback, "FHIR backend push: ensure_patient failed, using local id");
                    fallback
                }
            };

            if let Err(e) = client.push_imaging_study(&imaging_study, &patient_server_id, token_ref).await {
                error!(study_uid = %event.study_uid, err = %e, "FHIR backend push: push_imaging_study failed");
            }
        }
    });
}
