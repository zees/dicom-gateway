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
//! STOW-RS async client for storing DICOM instances via DICOMweb.

use anyhow::{anyhow, Result};
use reqwest::Client;
use tracing::info;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;

#[derive(Clone)]
pub struct StowClient {
    base_url: String,
    client: Client,
}

impl StowClient {
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let client = tls::build_reqwest_client(OutboundTlsPaths {
            ca_cert: cfg.tls_ca_cert.as_deref(),
            client_cert: cfg.tls_client_cert.as_deref(),
            client_key: cfg.tls_client_key.as_deref(),
        })
        .expect("Failed to build STOW-RS HTTP client");
        Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            client,
        }
    }

    /// Construct a `StowClient` pointed at an arbitrary STOW-RS base URL, using
    /// the OS trust store for TLS.  Used by the SEND-RS origin-server role to
    /// deliver instances to a caller-supplied destination URL.
    pub fn new_with_base_url(base_url: &str) -> Result<Self> {
        let client = tls::build_reqwest_client(OutboundTlsPaths {
            ca_cert: None,
            client_cert: None,
            client_key: None,
        })?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
        })
    }

    /// Store a DICOM instance via STOW-RS.
    pub async fn store_instance(&self, dicom_bytes: &[u8], token: Option<&str>) -> Result<()> {
        let url = format!("{}/studies", self.base_url);
        info!(method = "POST", url = %url, bytes = dicom_bytes.len(), "STOW-RS request");
        let mut req = self
            .client
            .post(&url)
            .header("Content-Type", "application/dicom")
            .body(dicom_bytes.to_vec());
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow!("STOW-RS request failed: {}", e))?;
        if !resp.status().is_success() {
            return Err(anyhow!("STOW-RS failed: HTTP {}", resp.status()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_cfg(base_url: String) -> crate::config::DicomWebConfig {
        crate::config::DicomWebConfig {
            base_url,
            use_tls: Some(false),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
        }
    }

    #[tokio::test]
    async fn store_instance_posts_to_studies_with_dicom_content_type() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/studies"))
            .and(header("content-type", "application/dicom"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let client = StowClient::new(&test_cfg(server.uri()));
        client.store_instance(b"fake_dicom_bytes", None).await.unwrap();
    }

    #[tokio::test]
    async fn store_server_error_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/studies"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = StowClient::new(&test_cfg(server.uri()));
        assert!(client.store_instance(b"fake_dicom_bytes", None).await.is_err());
    }
}
