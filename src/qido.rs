//! QIDO-RS HTTP client.
//!
//! Designed to run inside a `tokio::task::spawn_blocking` closure, so it uses
//! the `reqwest` blocking API.  DICOMweb JSON responses are parsed into
//! `InMemDicomObject` values using the `dicom-json` crate.

use anyhow::{Context, Result};
use dicom_json::DicomJson;
use dicom_object::InMemDicomObject;
use std::collections::HashMap;
use tracing::{debug, info};

use crate::config::DicomWebConfig;

/// Synchronous QIDO-RS client (use inside `spawn_blocking`).
#[derive(Clone)]
pub struct QidoClient {
    base_url: String,
    http: reqwest::blocking::Client,
}

impl QidoClient {
    pub fn new(cfg: &DicomWebConfig) -> Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .build()
            .context("Failed to build HTTP client")?;
        Ok(Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            http,
        })
    }

    // ── Study-level query ─────────────────────────────────────────────────────

    pub fn query_studies(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<Vec<InMemDicomObject>> {
        let url = format!("{}/studies", self.base_url);
        self.get(&url, params)
    }

    // ── Series-level query ────────────────────────────────────────────────────

    pub fn query_series(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<Vec<InMemDicomObject>> {
        let url = format!("{}/series", self.base_url);
        self.get(&url, params)
    }

    // ── Instance-level query ──────────────────────────────────────────────────

    pub fn query_instances(
        &self,
        params: &HashMap<String, String>,
    ) -> Result<Vec<InMemDicomObject>> {
        let url = format!("{}/instances", self.base_url);
        self.get(&url, params)
    }

    // ── Internal ──────────────────────────────────────────────────────────────

    fn get(
        &self,
        url: &str,
        params: &HashMap<String, String>,
    ) -> Result<Vec<InMemDicomObject>> {
        let param_str: Vec<String> = params
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect();
        let query_display = param_str.join("&");

        info!(
            method = "GET",
            url = url,
            params = %query_display,
            "QIDO-RS request"
        );

        let response = self
            .http
            .get(url)
            .query(params)
            .header("Accept", "application/dicom+json")
            .send()
            .with_context(|| format!("HTTP GET failed: {}", url))?;

        let status = response.status();
        let status_code = status.as_u16();

        debug!(url = url, status = status_code, "QIDO-RS response received");

        if status == reqwest::StatusCode::NO_CONTENT {
            info!(url = url, matches = 0, "QIDO-RS response: no matches");
            return Ok(vec![]);
        }

        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            anyhow::bail!(
                "QIDO-RS server returned {}: {}",
                status_code,
                body.chars().take(256).collect::<String>()
            );
        }

        let body_text = response
            .text()
            .with_context(|| "Failed to read QIDO-RS response body")?;

        debug!(
            url = url,
            body_bytes = body_text.len(),
            "QIDO-RS raw response body"
        );

        // The response is a JSON array of DICOM datasets; dicom-json handles the
        // DICOMweb JSON → InMemDicomObject conversion.
        let wrapped: Vec<DicomJson<InMemDicomObject>> = serde_json::from_str(&body_text)
            .with_context(|| "Failed to parse QIDO-RS JSON response")?;
        let objects: Vec<InMemDicomObject> =
            wrapped.into_iter().map(|dj| dj.into_inner()).collect();

        info!(
            url = url,
            matches = objects.len(),
            "QIDO-RS response: {} match(es)",
            objects.len()
        );

        Ok(objects)
    }
}
