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
//! WADO-RS async client for retrieving DICOM instances.
//!
//! Used by the C-GET handler to fetch instances from the DICOMWeb server and
//! send them back to the SCU as C-STORE sub-operations.
//!
//! Instances are streamed over a channel: each one is sent as soon as its
//! multipart boundary arrives, without waiting for the full response. Only the
//! File Meta group of each Part-10 part is parsed; the dataset bytes are
//! forwarded verbatim in their original transfer syntax. Any transcoding to
//! match a negotiated DIMSE context happens at the sub-op send site.

use anyhow::{anyhow, Result};
use dicom_object::FileMetaTable;
use futures_util::StreamExt;
use memchr::memmem;
use tokio::sync::mpsc;
use tracing::info;

use crate::backend::InstanceData;
use crate::config::DicomWebConfig;

/// Async WADO-RS client.
#[derive(Clone)]
pub struct WadoClient {
    base_url: String,
    client: reqwest::Client,
}

impl WadoClient {
    /// Convenience constructor building a dedicated HTTP client.
    /// Prefer [`WadoClient::with_client`] with a shared client in production.
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let client = super::build_http_client(cfg).expect("Failed to build WADO-RS HTTP client");
        Self::with_client(cfg, client)
    }

    pub fn with_client(cfg: &DicomWebConfig, client: reqwest::Client) -> Self {
        Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            client,
        }
    }

    /// Retrieve all instances in a study, streamed as they arrive.
    pub async fn retrieve_study(
        &self,
        study_uid: &str,
        token: Option<&str>,
    ) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let url = format!("{}/studies/{}", self.base_url, study_uid);
        self.retrieve_stream(url, token).await
    }

    /// Retrieve all instances in a series, streamed as they arrive.
    pub async fn retrieve_series(
        &self,
        study_uid: &str,
        series_uid: &str,
        token: Option<&str>,
    ) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let url = format!(
            "{}/studies/{}/series/{}",
            self.base_url, study_uid, series_uid
        );
        self.retrieve_stream(url, token).await
    }

    /// Retrieve a single instance, streamed as it arrives.
    pub async fn retrieve_instance(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        token: Option<&str>,
    ) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let url = format!(
            "{}/studies/{}/series/{}/instances/{}",
            self.base_url, study_uid, series_uid, sop_uid
        );
        self.retrieve_stream(url, token).await
    }

    /// Start a WADO-RS request and spawn a background task that feeds
    /// instances into the returned channel as multipart boundaries arrive.
    async fn retrieve_stream(&self, url: String, token: Option<&str>) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        info!(method = "GET", url = %url, "WADO-RS request");

        let mut req = self
            .client
            .get(&url)
            .header(
                reqwest::header::ACCEPT,
                "multipart/related; type=\"application/dicom\"",
            );
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| anyhow!("WADO-RS request failed: {}", e))?;

        if !resp.status().is_success() {
            return Err(anyhow!("WADO-RS returned status {}", resp.status()));
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let boundary = extract_boundary(&content_type)
            .ok_or_else(|| {
                anyhow!("No multipart boundary in WADO-RS Content-Type: {}", content_type)
            })?
            .to_string();

        // Channel depth of 4: the downloader can stay up to 4 instances ahead
        // of the C-STORE sender, hiding download latency behind DIMSE round-trips.
        let (tx, rx) = mpsc::channel(4);

        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut parser = IncrementalMultipartParser::new(&boundary);
            let mut count = 0usize;

            while let Some(chunk_result) = stream.next().await {
                match chunk_result {
                    Err(e) => {
                        let _ = tx
                            .send(Err(anyhow!("WADO-RS stream error: {}", e)))
                            .await;
                        return;
                    }
                    Ok(chunk) => {
                        parser.feed(&chunk);
                        loop {
                            match parser.try_extract() {
                                PartResult::Part(data) => {
                                    count += 1;
                                    if tx.send(parse_dicom_part(data)).await.is_err() {
                                        return; // C-GET handler dropped the receiver
                                    }
                                }
                                PartResult::End => {
                                    info!(url = %url, instances = count, "WADO-RS stream complete");
                                    return;
                                }
                                PartResult::Incomplete => break,
                            }
                        }
                    }
                }
            }
            // HTTP stream ended without a closing delimiter — treat as complete.
            info!(url = %url, instances = count, "WADO-RS stream complete");
        });

        Ok(rx)
    }
}

// ── Incremental multipart parser ──────────────────────────────────────────────

enum PartResult {
    /// A complete part body was extracted from the buffer.
    Part(Vec<u8>),
    /// The closing `--boundary--` delimiter was found; no more parts.
    End,
    /// Not enough data yet; call `feed` with the next chunk and retry.
    Incomplete,
}

struct IncrementalMultipartParser {
    /// `--<boundary>` as bytes.
    delim: Vec<u8>,
    /// Precomputed searcher for `delim` (SIMD-accelerated substring search).
    finder: memmem::Finder<'static>,
    buf: Vec<u8>,
    /// Whether the first boundary has been located in `buf`.
    past_first_boundary: bool,
    /// Absolute offset into `buf` up to which the current part's body has
    /// already been scanned for the next delimiter without a match. Lets the
    /// scan resume where it left off instead of rescanning the whole body on
    /// every fed chunk (which is quadratic for large parts).
    body_scanned: usize,
}

impl IncrementalMultipartParser {
    fn new(boundary: &str) -> Self {
        let delim = format!("--{}", boundary).into_bytes();
        Self {
            finder: memmem::Finder::new(&delim).into_owned(),
            delim,
            buf: Vec::new(),
            past_first_boundary: false,
            body_scanned: 0,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    fn try_extract(&mut self) -> PartResult {
        // ── Step 1: locate the first boundary (discard any preamble) ─────────
        if !self.past_first_boundary {
            let Some(d_off) = self.finder.find(&self.buf) else {
                // Boundary may be split across chunks; keep the last
                // (delim.len()-1) bytes so we don't discard a partial match.
                let keep = self.delim.len().saturating_sub(1);
                let len = self.buf.len();
                if len > keep {
                    self.buf.drain(..len - keep);
                }
                return PartResult::Incomplete;
            };
            self.buf.drain(..d_off);
            self.past_first_boundary = true;
        }

        // Invariant: buf starts with `--boundary` from here on.
        let after_delim = self.delim.len();

        if self.buf.len() < after_delim + 2 {
            return PartResult::Incomplete;
        }

        // ── Step 2: detect closing delimiter (`--boundary--`) ─────────────────
        if self.buf.get(after_delim..after_delim + 2) == Some(b"--") {
            return PartResult::End;
        }

        // ── Step 3: skip CRLF after boundary line ─────────────────────────────
        let header_start = if self.buf.get(after_delim..after_delim + 2) == Some(b"\r\n") {
            after_delim + 2
        } else if self.buf.get(after_delim) == Some(&b'\n') {
            after_delim + 1
        } else {
            after_delim
        };

        // ── Step 4: find end of part headers ─────────────────────────────────
        let rest = &self.buf[header_start..];
        let body_start = if let Some(off) = memmem::find(rest, b"\r\n\r\n") {
            header_start + off + 4
        } else if let Some(off) = memmem::find(rest, b"\n\n") {
            header_start + off + 2
        } else {
            return PartResult::Incomplete;
        };

        // ── Step 5: find next boundary (marks end of this part's body) ────────
        // Resume where the previous scan stopped, minus an overlap of
        // (delim.len()-1) bytes in case the delimiter is split across chunks.
        let resume = self
            .body_scanned
            .saturating_sub(self.delim.len() - 1)
            .max(body_start);
        let Some(next_d) = self.finder.find(&self.buf[resume..]) else {
            self.body_scanned = self.buf.len();
            return PartResult::Incomplete;
        };

        let raw_end = resume + next_d;
        self.body_scanned = 0;

        // Strip the trailing CRLF that precedes the boundary (per RFC 2046).
        let body_end = if raw_end >= 2 && &self.buf[raw_end - 2..raw_end] == b"\r\n" {
            raw_end - 2
        } else if raw_end >= 1 && self.buf[raw_end - 1] == b'\n' {
            raw_end - 1
        } else {
            raw_end
        };

        let part_data = self.buf[body_start..body_end].to_vec();
        // Drain everything up to the next boundary so the next call starts there.
        self.buf.drain(..raw_end);

        PartResult::Part(part_data)
    }
}

// ── Shared helpers ────────────────────────────────────────────────────────────

fn extract_boundary(content_type: &str) -> Option<&str> {
    content_type.split(';').find_map(|part| {
        part.trim()
            .strip_prefix("boundary=")
            .map(|b| b.trim_matches('"'))
    })
}

// ── DICOM PS3.10 parsing ──────────────────────────────────────────────────────

const DICM_MAGIC: &[u8] = b"DICM";
const PREAMBLE_LEN: usize = 128;

/// Extract an instance from a Part-10 part by parsing only its File Meta group.
///
/// Everything needed for forwarding — SOP Class/Instance UID and transfer
/// syntax — lives in the meta group; the bytes after it are the dataset in
/// exactly that transfer syntax and are passed through without decoding.
/// The 128-byte preamble is optional (WADO-RS servers normally send it).
fn parse_dicom_part(data: Vec<u8>) -> Result<InstanceData> {
    let meta_start = if data.len() >= DICM_MAGIC.len() && data[..DICM_MAGIC.len()] == *DICM_MAGIC {
        0
    } else if data.len() >= PREAMBLE_LEN + DICM_MAGIC.len()
        && data[PREAMBLE_LEN..PREAMBLE_LEN + DICM_MAGIC.len()] == *DICM_MAGIC
    {
        PREAMBLE_LEN
    } else {
        return Err(anyhow!(
            "WADO-RS part is not a DICOM file: missing DICM magic code"
        ));
    };

    let mut cursor = std::io::Cursor::new(&data[meta_start..]);
    let meta = FileMetaTable::from_reader(&mut cursor)
        .map_err(|e| anyhow!("Failed to parse file meta group from WADO-RS part: {}", e))?;
    // from_reader consumes exactly the magic code + meta group (bounded by the
    // group length element), so the cursor now points at the dataset.
    let dataset_start = meta_start + cursor.position() as usize;

    Ok(InstanceData {
        sop_class_uid: meta.media_storage_sop_class_uid().to_string(),
        sop_instance_uid: meta.media_storage_sop_instance_uid().to_string(),
        transfer_syntax: meta.transfer_syntax().to_string(),
        // Zero-copy view past the preamble + meta group.
        bytes: bytes::Bytes::from(data).slice(dataset_start..),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_object::{FileDicomObject, FileMetaTableBuilder};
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

    fn make_dicom_part(sop_class_uid: &str, sop_instance_uid: &str) -> Vec<u8> {
        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid(sop_class_uid)
            .media_storage_sop_instance_uid(sop_instance_uid)
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .expect("build file meta");
        let file_obj = FileDicomObject::new_empty_with_meta(meta);
        let mut bytes = Vec::new();
        file_obj.write_all(&mut bytes).expect("write DICOM");
        bytes
    }

    fn make_multipart_body(boundary: &str, parts: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for part in parts {
            body.extend_from_slice(format!("--{}\r\n", boundary).as_bytes());
            body.extend_from_slice(b"Content-Type: application/dicom\r\n\r\n");
            body.extend_from_slice(part);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{}--\r\n", boundary).as_bytes());
        body
    }

    #[tokio::test]
    async fn retrieve_instance_parses_sop_uids() {
        let server = MockServer::start().await;
        let boundary = "dicom_test_boundary";
        let sop_class = "1.2.840.10008.5.1.4.1.1.2";
        let sop_uid = "1.2.840.99999.1.2.3.4";
        let part = make_dicom_part(sop_class, sop_uid);
        let body = make_multipart_body(boundary, &[part]);
        let ct = format!(
            "multipart/related; type=\"application/dicom\"; boundary={}",
            boundary
        );

        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        let mut rx = client.retrieve_instance("S1", "SE1", "I1", None).await.unwrap();
        let instance = rx.recv().await.unwrap().unwrap();
        assert_eq!(instance.sop_class_uid, sop_class);
        assert_eq!(instance.sop_instance_uid, sop_uid);
        assert_eq!(instance.transfer_syntax, "1.2.840.10008.1.2.1");
    }

    /// The dataset must be forwarded byte-identical: everything after the
    /// preamble + File Meta group, without any decode/re-encode round trip.
    #[test]
    fn parse_dicom_part_passes_dataset_bytes_through_verbatim() {
        use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
            .media_storage_sop_instance_uid("1.2.3.4")
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .expect("build file meta");
        let mut file_obj = FileDicomObject::new_empty_with_meta(meta);
        file_obj.put(DataElement::new(
            Tag(0x0008, 0x0018),
            VR::UI,
            PrimitiveValue::Str("1.2.3.4".to_string()),
        ));
        file_obj.put(DataElement::new(
            Tag(0x0020, 0x4000),
            VR::LT,
            PrimitiveValue::Str("comment payload".to_string()),
        ));

        let mut expected = Vec::new();
        file_obj.write_dataset(&mut expected).expect("write dataset");
        let mut part = Vec::new();
        file_obj.write_all(&mut part).expect("write part");

        let instance = parse_dicom_part(part).unwrap();
        assert_eq!(instance.sop_instance_uid, "1.2.3.4");
        assert!(!expected.is_empty());
        assert_eq!(instance.bytes, expected);
    }

    #[test]
    fn parse_dicom_part_accepts_missing_preamble() {
        let part = make_dicom_part("1.2.840.10008.5.1.4.1.1.2", "1.2.3.5");
        let no_preamble = part[128..].to_vec(); // starts directly at "DICM"

        let instance = parse_dicom_part(no_preamble).unwrap();
        assert_eq!(instance.sop_instance_uid, "1.2.3.5");
        assert_eq!(instance.transfer_syntax, "1.2.840.10008.1.2.1");
    }

    #[test]
    fn parse_dicom_part_rejects_non_dicom_payload() {
        assert!(parse_dicom_part(b"this is not dicom".to_vec()).is_err());
    }

    #[tokio::test]
    async fn retrieve_streams_multiple_parts() {
        let server = MockServer::start().await;
        let boundary = "multi_boundary";
        let parts: Vec<Vec<u8>> = (0..3)
            .map(|i| make_dicom_part("1.2.840.10008.5.1.4.1.1.2", &format!("1.2.3.{}", i)))
            .collect();
        let body = make_multipart_body(boundary, &parts);
        let ct = format!(
            "multipart/related; type=\"application/dicom\"; boundary={}",
            boundary
        );

        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/ALL"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        let mut rx = client.retrieve_instance("S1", "SE1", "ALL", None).await.unwrap();
        let mut count = 0usize;
        while let Some(result) = rx.recv().await {
            result.unwrap();
            count += 1;
        }
        assert_eq!(count, 3);
    }

    // ── Incremental parser unit tests ─────────────────────────────────────────

    /// Feed `body` into a fresh parser in `chunk_size` slices and collect the
    /// extracted parts. Returns the parts and whether the closing delimiter
    /// was reached.
    fn collect_parts(body: &[u8], boundary: &str, chunk_size: usize) -> (Vec<Vec<u8>>, bool) {
        let mut parser = IncrementalMultipartParser::new(boundary);
        let mut parts = Vec::new();
        for chunk in body.chunks(chunk_size) {
            parser.feed(chunk);
            loop {
                match parser.try_extract() {
                    PartResult::Part(p) => parts.push(p),
                    PartResult::End => return (parts, true),
                    PartResult::Incomplete => break,
                }
            }
        }
        (parts, false)
    }

    /// Byte-by-byte feeding exercises every possible split position, in
    /// particular delimiters split across chunk boundaries during the body
    /// scan (the resume-with-overlap path).
    #[test]
    fn parser_extracts_parts_at_every_chunk_split() {
        let boundary = "split_bnd";
        let payloads = [
            b"first part payload".to_vec(),
            b"second\r\npart--with tricky bytes".to_vec(),
        ];
        let body = make_multipart_body(boundary, &payloads);
        let (parts, ended) = collect_parts(&body, boundary, 1);
        assert!(ended, "closing delimiter must be recognised");
        assert_eq!(parts, payloads);
    }

    /// Regression guard for the quadratic body rescan: a multi-MB part fed in
    /// small chunks must come out byte-identical (and parse in linear time).
    #[test]
    fn parser_handles_large_part_in_small_chunks() {
        let boundary = "large_bnd";
        // Consecutive values mod 251 never contain "--" (two equal adjacent
        // bytes), so the payload cannot collide with the delimiter.
        let payload: Vec<u8> = (0..3usize * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let body = make_multipart_body(boundary, std::slice::from_ref(&payload));
        let (parts, ended) = collect_parts(&body, boundary, 1024);
        assert!(ended, "closing delimiter must be recognised");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0], payload);
    }

    #[tokio::test]
    async fn retrieve_server_error_returns_err() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        assert!(client.retrieve_instance("S1", "SE1", "I1", None).await.is_err());
    }
}
