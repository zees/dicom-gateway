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
//!
//! Instances are posted as `multipart/related` with one `application/dicom`
//! part per request (PS3.18 §10.5). The part is a complete Part-10 file: the
//! File Meta group is synthesized from the instance identifiers, and the
//! dataset bytes are streamed into the request body without copying.

use anyhow::{anyhow, Result};
use bytes::Bytes;
use reqwest::Client;
use tracing::info;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::backend::InstanceData;
use crate::config::DicomWebConfig;
use crate::dicomweb::part10::instance_part10_header;
use crate::perf::{BackendRequest, RequestKind};

/// Fixed multipart boundary. Long and specific enough that a collision with
/// DICOM payload bytes is not a practical concern.
const BOUNDARY: &str = "dicom-gateway-stow-boundary-7f3a9c52e81b4d6a";

#[derive(Clone)]
pub struct StowClient {
    base_url: String,
    client: Client,
}

impl StowClient {
    /// Convenience constructor building a dedicated HTTP client.
    /// Prefer [`StowClient::with_client`] with a shared client in production.
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let client = super::build_http_client(cfg).expect("Failed to build STOW-RS HTTP client");
        Self::with_client(cfg, client)
    }

    pub fn with_client(cfg: &DicomWebConfig, client: reqwest::Client) -> Self {
        Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            client,
        }
    }

    /// Construct a `StowClient` pointed at an arbitrary STOW-RS base URL, using
    /// the OS trust store for TLS.  Used by the SEND-RS origin-server role to
    /// deliver instances to a caller-supplied destination URL.
    pub fn new_with_base_url(base_url: &str) -> Result<Self> {
        let client = super::with_timeouts(tls::reqwest_builder(OutboundTlsPaths {
            ca_cert: None,
            client_cert: None,
            client_key: None,
        })?)?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
        })
    }

    /// Store a DICOM instance via STOW-RS.
    pub async fn store_instance(&self, instance: &InstanceData, token: Option<&str>) -> Result<()> {
        let url = format!("{}/studies", self.base_url);
        info!(method = "POST", url = %url, bytes = instance.payload.len(), "STOW-RS request");
        let mut request = BackendRequest::current(RequestKind::Stow);
        request.target("POST", &self.base_url, &url, &[]);

        // Prologue chunk: part headers + preamble + DICM magic + file meta.
        let mut prologue =
            format!("--{BOUNDARY}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
        prologue.extend_from_slice(&instance_part10_header(instance)?);
        let epilogue = format!("\r\n--{BOUNDARY}--\r\n").into_bytes();

        // Stream the part: an in-memory dataset shares its buffer with the
        // caller, a file-backed one is read as it is sent — no copy either way.
        use futures_util::StreamExt as _;
        let chunks = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(prologue.into())])
            .chain(instance.payload.stream())
            .chain(futures_util::stream::iter([Ok(Bytes::from(epilogue))]));
        let body = reqwest::Body::wrap_stream(request.upload(chunks));

        let mut req = self
            .client
            .post(&url)
            .header(
                "Content-Type",
                format!("multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}"),
            )
            .body(body);
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = request.uploading(req.send()).await.map_err(|e| {
            request.failed(super::describe(&e));
            anyhow!("STOW-RS request failed: {}", e)
        })?;
        request.responded(resp.status().as_u16());
        if !resp.status().is_success() {
            return Err(anyhow!("STOW-RS failed: HTTP {}", resp.status()));
        }
        request.complete();
        Ok(())
    }
}

impl StowClient {
    /// Store a DICOM instance via JSON STOW-RS (`[dicomweb] encoding =
    /// "json"`): the dataset as DICOM JSON, then its bulk data, each part
    /// named by the `BulkDataURI` it answers. Compressed pixel data goes as
    /// one part per frame in its own media type.
    pub async fn store_instance_json(&self, instance: &InstanceData, token: Option<&str>) -> Result<()> {
        let url = format!("{}/studies", self.base_url);
        let mut request = BackendRequest::current(RequestKind::Stow);
        request.target("POST", &self.base_url, &url, &[]);

        let payload = instance.payload.clone();
        let ts = instance.transfer_syntax.clone();
        let sop = instance.sop_instance_uid.clone();
        let base = self.base_url.clone();
        let body = tokio::task::spawn_blocking(move || json_stow_body(&payload.bytes()?, &ts, &sop, &base))
            .await
            .map_err(|e| anyhow!("JSON STOW-RS encoding task failed: {e}"))??;
        info!(method = "POST", url = %url, bytes = body.len(), "JSON STOW-RS request");

        use futures_util::StreamExt as _;
        let chunks = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(Bytes::from(body))]).boxed();
        let mut req = self
            .client
            .post(&url)
            .header(
                "Content-Type",
                format!("multipart/related; type=\"application/dicom+json\"; boundary={BOUNDARY}"),
            )
            .body(reqwest::Body::wrap_stream(request.upload(chunks)));
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = request.uploading(req.send()).await.map_err(|e| {
            request.failed(super::describe(&e));
            anyhow!("JSON STOW-RS request failed: {}", e)
        })?;
        request.responded(resp.status().as_u16());
        // One instance per request: anything but 200 means it was not stored.
        if resp.status() != reqwest::StatusCode::OK {
            let status = resp.status();
            let answer = resp.text().await.unwrap_or_default();
            return Err(anyhow!("JSON STOW-RS failed: HTTP {status} {}", answer.chars().take(300).collect::<String>()));
        }
        request.complete();
        Ok(())
    }
}

/// The multipart body of a JSON STOW-RS of one bare dataset.
fn json_stow_body(dataset: &[u8], ts_uid: &str, sop_uid: &str, base_url: &str) -> Result<Vec<u8>> {
    use crate::dicomweb::{json::BulkUris, part10_read::InstanceMeta};
    let meta = InstanceMeta::from_bytes(dataset, ts_uid)?;
    let uid = |tag| meta.uid(tag).unwrap_or_default();
    let uris = BulkUris::new(base_url).instance(&uid(dicom_core::Tag(0x0020, 0x000D)), &uid(dicom_core::Tag(0x0020, 0x000E)), sop_uid);
    let json = serde_json::to_vec(&[meta.to_json(&uris)])?;

    let mut body = format!("--{BOUNDARY}\r\nContent-Type: application/dicom+json\r\n\r\n").into_bytes();
    body.extend_from_slice(&json);
    body.extend_from_slice(b"\r\n");
    let mut paths: Vec<_> = meta.bulk.iter().collect();
    paths.sort();
    for path in paths {
        let value = meta.read_bulk(path)?;
        let content_type = if value.native {
            "application/octet-stream".to_string()
        } else {
            format!("{}; transfer-syntax={}", value.media_type, value.transfer_syntax)
        };
        for part in &value.parts {
            body.extend_from_slice(
                format!("--{BOUNDARY}\r\nContent-Type: {content_type}\r\nContent-Location: {}\r\n\r\n", uris.uri(path))
                    .as_bytes(),
            );
            for piece in part {
                body.extend_from_slice(&piece.bytes()?);
            }
            body.extend_from_slice(b"\r\n");
        }
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    Ok(body)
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
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        }
    }

    fn test_instance() -> InstanceData {
        InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
            sop_instance_uid: "1.2.3.4.5".to_string(),
            transfer_syntax: "1.2.840.10008.1.2.1".to_string(),
            payload: Bytes::from_static(b"fake_dataset_bytes").into(),
        }
    }

    #[tokio::test]
    async fn store_instance_posts_multipart_part10_to_studies() {
        let server = MockServer::start().await;
        let expected_ct =
            format!("multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}");
        Mock::given(method("POST"))
            .and(path("/studies"))
            .and(header("content-type", expected_ct.as_str()))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let instance = test_instance();
        let client = StowClient::new(&test_cfg(server.uri()));
        client.store_instance(&instance, None).await.unwrap();

        // Inspect the raw body: one multipart part holding a Part-10 file
        // whose meta group matches the instance and whose dataset bytes are
        // forwarded verbatim.
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = &requests[0].body;

        let prefix = format!("--{BOUNDARY}\r\nContent-Type: application/dicom\r\n\r\n");
        assert!(body.starts_with(prefix.as_bytes()), "part framing missing");
        let suffix = format!("\r\n--{BOUNDARY}--\r\n");
        assert!(body.ends_with(suffix.as_bytes()), "closing delimiter missing");

        let part = &body[prefix.len()..body.len() - suffix.len()];
        assert_eq!(&part[128..132], b"DICM", "DICM magic must follow the 128-byte preamble");

        let mut cursor = std::io::Cursor::new(&part[128..]);
        let meta = dicom_object::FileMetaTable::from_reader(&mut cursor).unwrap();
        assert_eq!(meta.media_storage_sop_class_uid(), instance.sop_class_uid);
        assert_eq!(meta.media_storage_sop_instance_uid(), instance.sop_instance_uid);
        assert_eq!(meta.transfer_syntax(), instance.transfer_syntax);

        let dataset = &part[128 + cursor.position() as usize..];
        assert_eq!(dataset, b"fake_dataset_bytes", "dataset must pass through verbatim");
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
        assert!(client.store_instance(&test_instance(), None).await.is_err());
    }
}
