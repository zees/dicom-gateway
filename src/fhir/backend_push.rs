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
//! Push newly-stored DICOM instances to an external FHIR R4 server.
//!
//! Triggered by the same `SubscriptionEvent` broadcast used for FHIR frontend
//! subscriptions. Selected with `[fhir] mode = "remote"` — mutually exclusive
//! with the local FHIR frontend (`mode = "local"`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::{
    app_state::AppState,
    archive::CfindFilters,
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

        let http = match tls::build_reqwest_client_multi_pin(
            &ca_paths,
            cfg.tls_client_cert.as_deref(),
            cfg.tls_client_key.as_deref(),
        ) {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    err = ?e,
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
        debug!(endpoint = %oauth.token_endpoint, "FHIR push: requesting OAuth token");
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
        debug!(url = %url, "FHIR push: GET Patient (search by identifier)");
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
            debug!(patient_server_id = %id, "FHIR push: Patient already exists, reusing id");
            return Ok(id);
        }

        // Not found — create it
        let url = format!("{}/Patient", self.base_url());
        debug!(url = %url, "FHIR push: POST Patient (creating new resource)");
        let mut req = self.http.post(&url)
            .header(CONTENT_TYPE, "application/fhir+json")
            .json(patient_json);
        if let Some(h) = Self::auth_header(token) { req = req.header(h.0, h.1); }

        let resp = req.send().await.context("POST Patient failed")?;
        if !resp.status().is_success() {
            return Err(anyhow!("POST Patient returned {}", resp.status()));
        }

        let created: Value = resp.json().await.context("POST Patient response not JSON")?;
        let id = created["id"]
            .as_str()
            .ok_or_else(|| anyhow!("POST Patient response missing id"))?
            .to_string();
        info!(patient_server_id = %id, "Patient created on FHIR server");
        Ok(id)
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
        debug!(url = %search_url, "FHIR push: GET ImagingStudy (search by identifier)");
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
            debug!(url = %url, study_uid, "FHIR push: POST ImagingStudy (creating new resource)");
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
            // Replace remote with the locally-rebuilt resource (gateway is source
            // of truth for DICOM-derived fields) and PUT under the server's id.
            let remote_id = bundle["entry"][0]["resource"]["id"]
                .as_str()
                .ok_or_else(|| anyhow!("Remote ImagingStudy missing id"))?
                .to_string();

            let body = build_update_body(&remote_id, &study_json);

            let url = format!("{}/ImagingStudy/{remote_id}", self.base_url());
            debug!(url = %url, study_uid, remote_id, "FHIR push: PUT ImagingStudy");
            let mut req = self.http.put(&url)
                .header(CONTENT_TYPE, "application/fhir+json")
                .json(&body);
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

/// Build the PUT body for an existing ImagingStudy.
///
/// The local archive is the source of truth for every DICOM-derived field, so
/// the locally-built resource is used as-is. Only the server-assigned `id` is
/// stamped in so the URL and body agree. HAPI maintains `meta.versionId` and
/// `meta.lastUpdated` on its side and ignores any values the client sends.
fn build_update_body(remote_id: &str, local: &Value) -> Value {
    let mut out = local.clone();
    out["id"] = Value::String(remote_id.to_string());
    out
}

// ── Background task ───────────────────────────────────────────────────────────

/// Push a study only after this much idle time has passed since its last event.
/// Coalesces bursts of C-STOREs for the same study into one FHIR upsert.
const PUSH_DEBOUNCE: Duration = Duration::from_secs(3);

/// How often the debounce task scans for studies that have gone idle.
const DEBOUNCE_TICK: Duration = Duration::from_millis(500);

pub fn start_fhir_backend_push_task(
    config: FhirConfig,
    state: Arc<AppState>,
    mut rx: tokio::sync::broadcast::Receiver<SubscriptionEvent>,
) {
    let client = Arc::new(FhirPushClient::new(&config));
    tokio::spawn(async move {
        // study_uid → time of most recent event arrival
        let mut pending: std::collections::HashMap<String, Instant> =
            std::collections::HashMap::new();
        let mut ticker = tokio::time::interval(DEBOUNCE_TICK);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                recv = rx.recv() => match recv {
                    Ok(event) => {
                        debug!(
                            study_uid = %event.study_uid,
                            series_uid = %event.series_uid,
                            sop_uid = %event.sop_uid,
                            "FHIR push: arming debounce for study"
                        );
                        pending.insert(event.study_uid, Instant::now());
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(skipped = n, "FHIR backend push task lagged; events dropped");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = ticker.tick() => {
                    let now = Instant::now();
                    let ready: Vec<String> = pending.iter()
                        .filter(|(_, t)| now.duration_since(**t) >= PUSH_DEBOUNCE)
                        .map(|(k, _)| k.clone())
                        .collect();
                    for study_uid in ready {
                        pending.remove(&study_uid);
                        push_study(&state, &client, &study_uid).await;
                    }
                }
            }
        }
    });
}

/// Push the current snapshot of `study_uid` from the local archive to the FHIR
/// server. Best-effort: errors are logged and the study is not retried unless a
/// fresh event re-arms the debounce.
async fn push_study(state: &AppState, client: &FhirPushClient, study_uid: &str) {
    let store = match state.backend.as_ref() {
        Backend::LocalArchive(s) => Arc::clone(s),
        _ => return,
    };

    info!(study_uid, "FHIR push: pushing debounced study");

    let load_result = tokio::task::block_in_place(|| {
        let filters = CfindFilters {
            study_instance_uid: Some(study_uid.to_string()),
            ..Default::default()
        };
        let studies = store.find_studies(&filters)?;
        let study_row = studies.into_iter().next()
            .ok_or_else(|| anyhow!("Study not found in archive: {study_uid}"))?;

        let series_rows = store.find_series(&filters)?;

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
            error!(study_uid, err = ?e, "FHIR backend push: archive load failed");
            return;
        }
    };

    let patient_json = match serde_json::to_value(&patient) {
        Ok(v) => v,
        Err(e) => {
            error!(study_uid, err = ?e, "FHIR backend push: serialize Patient");
            return;
        }
    };

    let token = match client.get_token().await {
        Ok(t) => t,
        Err(e) => {
            error!(study_uid, err = ?e, "FHIR backend push: OAuth failed");
            return;
        }
    };
    let token_ref = token.as_deref();

    let patient_server_id = match client.ensure_patient(&patient_json, token_ref).await {
        Ok(id) => id,
        Err(e) => {
            let fallback = patient_fhir_id(patient.id.as_str().into());
            warn!(study_uid, err = ?e, fallback_id = %fallback, "FHIR backend push: ensure_patient failed, using local id");
            fallback
        }
    };

    if let Err(e) = client.push_imaging_study(&imaging_study, &patient_server_id, token_ref).await {
        error!(study_uid, err = ?e, "FHIR backend push: push_imaging_study failed");
    } else {
        info!(study_uid, "FHIR backend push: completed");
    }
}
