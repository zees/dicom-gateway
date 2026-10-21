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
//! QIDO-RS async client, backed by `reqwest`.
//!
//! Called with `.await` from the async `handle_connection` task;
//! blocking dicom-ul calls in that same task use `block_in_place`.

use anyhow::{anyhow, Result};
use dicom_core::Tag;
use dicom_json::from_value;
use dicom_object::InMemDicomObject;
use tracing::{debug, info};

use crate::config::DicomWebConfig;
use crate::perf::{BackendRequest, RequestKind};

/// Async QIDO-RS client wrapping [`DicomWebClient`].
#[derive(Clone)]
pub struct QidoClient {
    base_url: String,
    client: reqwest::Client,
}

impl QidoClient {
    /// Convenience constructor building a dedicated HTTP client.
    /// Prefer [`QidoClient::with_client`] with a shared client in production.
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let client = super::build_http_client(cfg).expect("Failed to build QIDO-RS HTTP client");
        Self::with_client(cfg, client)
    }

    pub fn with_client(cfg: &DicomWebConfig, client: reqwest::Client) -> Self {
        Self {
            client,
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
        }
    }

    // ── Study-level query ─────────────────────────────────────────────────────

    pub async fn query_studies(
        &self,
        filters: &[(Tag, String)],
        include_fields: &[Tag],
        token: Option<&str>,
    ) -> Result<Vec<InMemDicomObject>> {
        let url = format!("{}/studies", self.base_url);
        self.log_request(&url, filters);
        let matches = self
            .get_qido_results(&url, qido_filters(filters), include_fields, token)
            .await
            .map_err(|e| query_failed("studies", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    // ── Series-level query ────────────────────────────────────────────────────

    pub async fn query_series(
        &self,
        filters: &[(Tag, String)],
        include_fields: &[Tag],
        token: Option<&str>,
    ) -> Result<Vec<InMemDicomObject>> {
        // DICOM C-FIND at SERIES level always carries StudyInstanceUID (0020,000D).
        // The correct QIDO-RS URL is /studies/{uid}/series, not a flat /series with
        // the UID as a query parameter.
        const STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);

        let study_uid = filters
            .iter()
            .find(|(tag, _)| *tag == STUDY_INSTANCE_UID)
            .map(|(_, v)| v.as_str());

        let (url, request_filters) = if let Some(uid) = study_uid {
            (
                format!("{}/studies/{}/series", self.base_url, uid),
                qido_filters(
                    &filters
                        .iter()
                        .filter(|(tag, _)| *tag != STUDY_INSTANCE_UID)
                        .cloned()
                        .collect::<Vec<_>>(),
                ),
            )
        } else {
            (
                format!("{}/series", self.base_url),
                qido_filters(filters),
            )
        };

        self.log_request(&url, filters);
        let matches = self
            .get_qido_results(&url, request_filters, include_fields, token)
            .await
            .map_err(|e| query_failed("series", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    // ── Instance-level query ──────────────────────────────────────────────────

    pub async fn query_instances(
        &self,
        filters: &[(Tag, String)],
        include_fields: &[Tag],
        token: Option<&str>,
    ) -> Result<Vec<InMemDicomObject>> {
        const STUDY_INSTANCE_UID: Tag = Tag(0x0020, 0x000D);
        const SERIES_INSTANCE_UID: Tag = Tag(0x0020, 0x000E);

        let study_uid = filters
            .iter()
            .find(|(tag, _)| *tag == STUDY_INSTANCE_UID)
            .map(|(_, v)| v.as_str());
        let series_uid = filters
            .iter()
            .find(|(tag, _)| *tag == SERIES_INSTANCE_UID)
            .map(|(_, v)| v.as_str());

        let (url, request_filters) = match (study_uid, series_uid) {
            (Some(s), Some(se)) => (
                format!("{}/studies/{}/series/{}/instances", self.base_url, s, se),
                qido_filters(
                    &filters
                        .iter()
                        .filter(|(tag, _)| *tag != STUDY_INSTANCE_UID && *tag != SERIES_INSTANCE_UID)
                        .cloned()
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => (
                format!("{}/instances", self.base_url),
                qido_filters(filters),
            ),
        };

        self.log_request(&url, filters);
        let matches = self
            .get_qido_results(&url, request_filters, include_fields, token)
            .await
            .map_err(|e| query_failed("instances", e))?;
        self.log_response(&url, matches.len());
        Ok(matches)
    }

    async fn get_qido_results(
        &self,
        url: &str,
        mut filters: Vec<(String, String)>,
        include_fields: &[Tag],
        token: Option<&str>,
    ) -> Result<Vec<InMemDicomObject>> {
        filters.extend(include_fields.iter().map(|t| {
            ("includefield".to_string(), format!("{:04X}{:04X}", t.group(), t.element()))
        }));
        let mut request = BackendRequest::current(RequestKind::Qido);
        request.target("GET", &self.base_url, url, &filters);
        let mut req = self
            .client
            .get(url)
            .header(reqwest::header::ACCEPT, "application/dicom+json")
            .query(&filters);
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = super::retry::send_retrying(req, &mut request)
            .await
            .map_err(|e| super::request_failed("QIDO-RS", e))?;
        super::check_status("QIDO-RS", &resp)?;

        // The body first, then the parse, so the two are timed apart.
        let body = request.download(resp.bytes()).await.map_err(|e| {
            request.failed(super::describe(&e));
            anyhow!("QIDO-RS response body failed: {}", e.without_url())
        })?;
        request.received(body.len());
        request.complete();

        // PS3.18 lets a server answer "no matches" with 204 No Content, and
        // some answer 200 with an empty body: both are an empty result.
        if body.trim_ascii().is_empty() {
            return Ok(Vec::new());
        }
        let decoded = request.decode(|| -> Result<Vec<InMemDicomObject>> {
            let payload: Vec<serde_json::Value> = serde_json::from_slice(&body)
                .map_err(|e| anyhow!("Invalid QIDO-RS JSON response: {}", e))?;
            payload
                .into_iter()
                .map(|value| {
                    from_value::<InMemDicomObject>(value)
                        .map_err(|e| anyhow!("Invalid DICOM JSON object: {}", e))
                })
                .collect()
        });
        if let Err(e) = &decoded {
            request.failed(e);
        }
        decoded
    }

    // ── Logging helpers ───────────────────────────────────────────────────────

    fn log_request(&self, url: &str, filters: &[(Tag, String)]) {
        let filter_display: Vec<String> = filters
            .iter()
            .map(|(t, v)| format!("{:04X}{:04X}={}", t.group(), t.element(), v))
            .collect();
        info!(
            method = "GET",
            url = url,
            filters = %filter_display.join("&"),
            "QIDO-RS request"
        );
    }

    fn log_response(&self, url: &str, count: usize) {
        debug!(url = url, matches = count, "QIDO-RS response received");
        info!(
            url = url,
            matches = count,
            "QIDO-RS response: {} match(es)",
            count
        );
    }
}

/// Prefix a query failure with its level, unless it is already a classified
/// backend error (busy, timed out) — rewrapping as text would lose that.
fn query_failed(level: &str, e: anyhow::Error) -> anyhow::Error {
    if e.is::<crate::error::GatewayError>() {
        e
    } else {
        anyhow!("QIDO-RS {level} query failed: {e}")
    }
}

fn qido_filters(filters: &[(Tag, String)]) -> Vec<(String, String)> {
    filters
        .iter()
        .map(|(tag, value)| (format!("{:04X}{:04X}", tag.group(), tag.element()), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::Tag;
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_cfg(base_url: String) -> DicomWebConfig {
        DicomWebConfig {
            base_url,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    fn one_study_json() -> serde_json::Value {
        json!([{
            "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Doe^John"}]},
            "0020000D": {"vr": "UI", "Value": ["1.2.840.99999.1"]}
        }])
    }

    #[tokio::test]
    async fn query_studies_retries_a_busy_server() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(one_study_json()))
            .with_priority(2)
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        let results = client.query_studies(&[], &[], None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn query_studies_returns_parsed_dicom_objects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .and(header("accept", "application/dicom+json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(one_study_json()))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        let results = client.query_studies(&[], &[], None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn query_studies_passes_filter_as_query_param() {
        let server = MockServer::start().await;
        // PatientID = Tag(0x0010, 0x0020) → "00100020"
        Mock::given(method("GET"))
            .and(path("/studies"))
            .and(query_param("00100020", "P001"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        let filters = [(Tag(0x0010, 0x0020), "P001".to_string())];
        client.query_studies(&filters, &[], None).await.unwrap();
    }

    #[tokio::test]
    async fn query_series_uses_study_uid_in_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies/1.2.3/series"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        // StudyInstanceUID = Tag(0x0020, 0x000D)
        let filters = [(Tag(0x0020, 0x000D), "1.2.3".to_string())];
        client.query_series(&filters, &[], None).await.unwrap();
    }

    #[tokio::test]
    async fn query_instances_uses_nested_study_series_url() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies/1.2.3/series/4.5.6/instances"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        let filters = [
            (Tag(0x0020, 0x000D), "1.2.3".to_string()),
            (Tag(0x0020, 0x000E), "4.5.6".to_string()),
        ];
        client.query_instances(&filters, &[], None).await.unwrap();
    }

    /// "No matches" as 204 No Content, or as 200 with nothing in the body.
    #[tokio::test]
    async fn an_empty_answer_is_no_matches() {
        for answer in [ResponseTemplate::new(204), ResponseTemplate::new(200).set_body_string(" \r\n")] {
            let server = MockServer::start().await;
            Mock::given(method("GET")).and(path("/studies")).respond_with(answer).mount(&server).await;
            let client = QidoClient::new(&test_cfg(server.uri()));
            assert!(client.query_studies(&[], &[], None).await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn malformed_json_is_still_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>"))
            .mount(&server)
            .await;
        let client = QidoClient::new(&test_cfg(server.uri()));
        assert!(client.query_studies(&[], &[], None).await.is_err());
    }

    #[tokio::test]
    async fn non_success_status_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        assert!(client.query_studies(&[], &[], None).await.is_err());
    }

    #[tokio::test]
    async fn query_studies_passes_include_fields_as_includefield_params() {
        let server = MockServer::start().await;
        // StudyDescription = (0008,1030) requested as a return key
        Mock::given(method("GET"))
            .and(path("/studies"))
            .and(query_param("includefield", "00081030"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        client
            .query_studies(&[], &[Tag(0x0008, 0x1030)], None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn returned_object_has_expected_tag() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(200).set_body_json(one_study_json()))
            .mount(&server)
            .await;

        let client = QidoClient::new(&test_cfg(server.uri()));
        let results = client.query_studies(&[], &[], None).await.unwrap();
        // PatientName tag (0010,0010) must be present in the parsed result.
        assert!(results[0].element(Tag(0x0010, 0x0010)).is_ok());
    }
}
