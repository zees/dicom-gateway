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

use std::sync::Arc;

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
    /// Shared by the clones, so one backend's uploads take turns.
    gate: Arc<StoreGate>,
}

/// Payload size at or above which an upload has the backend to itself.
///
/// From dicom-browser, measured against a real transfer: objects from 12 MB
/// up kept the bottleneck queue full, 7.5 MB objects went through alongside
/// everything else without trouble.
const LARGE_PAYLOAD: u64 = 8 * 1024 * 1024;

/// Lets a large STOW-RS upload run alone.
///
/// A sustained large upload keeps the bottleneck queue on the way to the
/// server — a switch port, a NIC ring, the receiver's socket buffer — near
/// full. A short request arriving into it can lose its whole burst, and with
/// no packets behind it to trigger fast retransmit, TCP falls back to its
/// retransmission timer: dicom-browser measured a 20 KB POST taking 63 s next
/// to two ~100 MB uploads. So an upload of [`LARGE_PAYLOAD`] or more waits
/// until no other upload of this backend is running, and the others wait for
/// it; smaller ones run side by side. The lock is fair, so a large upload
/// waiting is not starved by a stream of small ones.
#[derive(Default)]
pub(super) struct StoreGate(tokio::sync::RwLock<()>);

/// Held while an upload is on the wire.
pub(super) enum StorePass<'a> {
    Shared(#[allow(dead_code)] tokio::sync::RwLockReadGuard<'a, ()>),
    Alone(#[allow(dead_code)] tokio::sync::RwLockWriteGuard<'a, ()>),
}

impl StoreGate {
    pub(super) async fn admit(&self, payload_len: u64) -> StorePass<'_> {
        if payload_len >= LARGE_PAYLOAD {
            StorePass::Alone(self.0.write().await)
        } else {
            StorePass::Shared(self.0.read().await)
        }
    }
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
            gate: Arc::default(),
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
            gate: Arc::default(),
        })
    }

    /// A POST of `body` to `{base}/studies`, built afresh for every attempt.
    fn post(
        &self,
        url: &str,
        content_type: &str,
        token: Option<&str>,
        body: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static,
        request: &mut BackendRequest,
    ) -> reqwest::RequestBuilder {
        let req = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(reqwest::Body::wrap_stream(request.upload(body)));
        match token {
            Some(tok) => req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}")),
            None => req,
        }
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
        let prologue = Bytes::from(prologue);
        let epilogue = Bytes::from(format!("\r\n--{BOUNDARY}--\r\n"));
        let content_type = format!("multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}");

        // Stream the part: an in-memory dataset shares its buffer with the
        // caller, a file-backed one is read as it is sent — no copy either way.
        use futures_util::StreamExt as _;
        let make = |request: &mut BackendRequest| {
            let chunks = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(prologue.clone())])
                .chain(instance.payload.stream())
                .chain(futures_util::stream::iter([Ok(epilogue.clone())]));
            self.post(&url, &content_type, token, chunks, request)
        };
        let resp = super::retry::post_retrying(make, &self.gate, instance.payload.len(), &mut request)
            .await
            .map_err(|e| super::request_failed("STOW-RS", e))?;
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

        let body = Bytes::from(body);
        let content_type = format!("multipart/related; type=\"application/dicom+json\"; boundary={BOUNDARY}");
        let make = |request: &mut BackendRequest| {
            let chunks = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(body.clone())]);
            self.post(&url, &content_type, token, chunks, request)
        };
        let resp = super::retry::post_retrying(make, &self.gate, body.len() as u64, &mut request)
            .await
            .map_err(|e| super::request_failed("JSON STOW-RS", e))?;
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

    /// A busy answer is retried, with the whole body sent again.
    #[tokio::test]
    async fn a_busy_server_gets_the_instance_again() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).with_priority(2).mount(&server).await;

        let client = StowClient::new(&test_cfg(server.uri()));
        client.store_instance(&test_instance(), None).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body, "the retry carries the same body");
        assert!(requests[1].body.windows(18).any(|w| w == b"fake_dataset_bytes"));
    }

    /// A connection closed without an answer — a stale keep-alive connection,
    /// say — is retried on a new one.
    #[tokio::test]
    async fn a_connection_closed_without_an_answer_is_retried() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for answer in [false, true] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                let mut buf = [0u8; 4096];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = sock.read(&mut buf).await.unwrap();
                    head.extend_from_slice(&buf[..n]);
                }
                if answer {
                    // Drain the small body, then answer.
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), sock.read(&mut buf)).await;
                    sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                }
                // First connection: dropped unanswered.
            }
        });

        let client = StowClient::new(&test_cfg(format!("http://{addr}")));
        client.store_instance(&test_instance(), None).await.unwrap();
    }

    /// A refusal is the server's answer; it is not sent again.
    #[tokio::test]
    async fn a_refused_instance_is_sent_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(409)).mount(&server).await;
        let client = StowClient::new(&test_cfg(server.uri()));
        assert!(client.store_instance(&test_instance(), None).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    /// Small uploads run side by side; a large one waits for them, and they
    /// for it.
    #[tokio::test]
    async fn a_large_upload_runs_alone() {
        use std::time::Duration;
        let gate = StoreGate::default();
        let small_a = gate.admit(1).await;
        let _small_b = tokio::time::timeout(Duration::from_millis(50), gate.admit(1))
            .await
            .expect("small uploads share the gate");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.admit(LARGE_PAYLOAD)).await.is_err(),
            "a large upload waits while others run"
        );
        drop(small_a);
        drop(_small_b);
        let large = gate.admit(LARGE_PAYLOAD).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.admit(1)).await.is_err(),
            "nothing runs beside a large upload"
        );
        drop(large);
        let _small = gate.admit(1).await;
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
