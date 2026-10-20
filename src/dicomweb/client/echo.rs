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

use crate::config::DicomWebConfig;
use crate::perf::{BackendRequest, RequestKind};

/// Send one probe, timed for the Performance tab. Only the status matters, so
/// the request is done once the headers are in.
async fn probe(
    base: &str,
    method: &'static str,
    url: &str,
    req: reqwest::RequestBuilder,
) -> reqwest::Result<reqwest::Response> {
    let mut request = BackendRequest::current(RequestKind::Echo);
    request.target(method, base, url, &[]);
    match request.attempt(req.send()).await {
        Ok(resp) => {
            request.responded(resp.status().as_u16());
            request.complete();
            Ok(resp)
        }
        Err(e) => {
            request.failed(super::describe(&e));
            Err(e)
        }
    }
}

/// `token` is the backend's fallback token as it is now, which may have been
/// replaced at runtime since `cfg` was read.
pub async fn echo_dicomweb(cfg: &DicomWebConfig, client: &reqwest::Client, token: Option<&str>) -> Result<()> {
    let base = cfg.base_url.trim_end_matches('/');
    // A backend that requires authentication would answer every probe below with
    // 401, which reads as "unreachable" rather than "unauthenticated" — so the
    // fallback token has to be presented here too.
    let bearer = |req: reqwest::RequestBuilder| match token {
        Some(tok) => req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}")),
        None => req,
    };

    // OPTIONS on the base URL: the DICOMweb capabilities probe (PS3.18 §8.9).
    // Some archives implement this but expose neither /health nor HEAD.
    let options_status = match probe(
        base,
        "OPTIONS",
        base,
        bearer(
            client
                .request(reqwest::Method::OPTIONS, base)
                .header("Accept", "application/dicom+json"),
        ),
    )
    .await
    {
        Ok(resp) if resp.status().is_success() => return Ok(()),
        Ok(resp) => resp.status().to_string(),
        Err(e) => format!("request failed ({e})"),
    };

    let health_url = format!("{}/health", base);
    let health_resp = probe(base, "GET", &health_url, bearer(client.get(&health_url)))
        .await
        .map_err(|e| anyhow!("DICOMWeb /health request failed: {}", e))?;

    if health_resp.status().is_success() {
        return Ok(());
    }

    let head_url = base.to_string();
    let head_resp = probe(base, "HEAD", &head_url, bearer(client.head(&head_url)))
        .await
        .map_err(|e| anyhow!("DICOMWeb HEAD request failed: {}", e))?;

    if !head_resp.status().is_success() {
        return Err(anyhow!(
            "DICOMWeb echo failed: OPTIONS returned {}, /health returned {}, HEAD returned {}",
            options_status,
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
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    #[tokio::test]
    async fn options_success_returns_ok() {
        let server = MockServer::start().await;
        Mock::given(method("OPTIONS"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        echo_dicomweb(&test_cfg(server.uri()), &reqwest::Client::new(), None).await.unwrap();
    }

    #[tokio::test]
    async fn health_endpoint_success_returns_ok() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        echo_dicomweb(&test_cfg(server.uri()), &reqwest::Client::new(), None).await.unwrap();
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

        echo_dicomweb(&test_cfg(server.uri()), &reqwest::Client::new(), None).await.unwrap();
    }

    #[tokio::test]
    async fn all_probes_fail_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("OPTIONS"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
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

        assert!(echo_dicomweb(&test_cfg(server.uri()), &reqwest::Client::new(), None).await.is_err());
    }
}
