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
use anyhow::{anyhow, Result};

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;

pub async fn echo_dicomweb(cfg: &DicomWebConfig) -> Result<()> {
    let client = tls::build_reqwest_client(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })?;

    let base = cfg.base_url.trim_end_matches('/');
    let health_url = format!("{}/health", base);

    let health_resp = client
        .get(&health_url)
        .send()
        .await
        .map_err(|e| anyhow!("DICOMWeb /health request failed: {}", e))?;

    if health_resp.status().is_success() {
        return Ok(());
    }

    let head_url = base.to_string();
    let head_resp = client
        .head(&head_url)
        .send()
        .await
        .map_err(|e| anyhow!("DICOMWeb HEAD request failed: {}", e))?;

    if !head_resp.status().is_success() {
        return Err(anyhow!(
            "DICOMWeb echo failed: /health returned {}, HEAD returned {}",
            health_resp.status(),
            head_resp.status()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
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
    async fn health_endpoint_success_returns_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        echo_dicomweb(&test_cfg(server.uri())).await.unwrap();
    }

    #[tokio::test]
    async fn health_fails_falls_back_to_head_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        echo_dicomweb(&test_cfg(server.uri())).await.unwrap();
    }

    #[tokio::test]
    async fn both_health_and_head_fail_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        assert!(echo_dicomweb(&test_cfg(server.uri())).await.is_err());
    }
}
