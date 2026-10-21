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
//! forwarded verbatim in the transfer syntax the server sent. Any transcoding
//! to match a negotiated DIMSE context happens at the sub-op send site.
//!
//! The `Accept` names no `transfer-syntax`, so a compliant server sends
//! Explicit VR Little Endian and decompresses pixel data to get there. That
//! is deliberate: the gateway cannot decompress pixel data itself
//! (`transcode_dataset`), so asking for `transfer-syntax=*` would hand a DIMSE
//! SCU that accepts only uncompressed syntaxes images it cannot be sent.

use anyhow::{anyhow, Result};
use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use memchr::memmem;
use tokio::sync::mpsc;
use tracing::info;

use crate::backend::{InstanceData, InstanceId, InstanceUids};
use crate::config::DicomWebConfig;
use crate::dicomweb::json::TagPath;
use crate::error::GatewayError;
use crate::dicomweb::part10::parse_part;
use crate::perf::{self, BackendRequest, RequestKind};

/// Instances of a JSON retrieve fetched and converted at once.
const JSON_INSTANCES_IN_FLIGHT: usize = 4;

/// Bulk data and frames exactly as the server holds them.
const ACCEPT_AS_STORED: &str = "multipart/related; type=\"application/octet-stream\"; transfer-syntax=*";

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
        self.retrieve_stream(self.instance_url(study_uid, series_uid, sop_uid), token).await
    }

    /// Fetch a single instance and read its response to the end, for a caller
    /// fetching many at once. `request` was started by the caller, so the row
    /// includes the wait for a connection.
    pub async fn fetch_instance(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
        token: Option<&str>,
        mut request: BackendRequest,
    ) -> Result<InstanceData> {
        let url = self.instance_url(study_uid, series_uid, sop_uid);
        let mut reader = self.open(&url, token, &mut request).await?;
        let first = reader.next_part(&mut request).await;
        // Read the closing delimiter too, so the connection can be reused and
        // the request counts as read to the end.
        while let Some(Ok(_)) = reader.next_part(&mut request).await {}
        match first {
            Some(part) => parse_part(part?),
            None => Err(anyhow!("WADO-RS returned no data for instance {sop_uid}")),
        }
    }

    /// Scheme, authority and path of the backend, without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The backend's WADO-RS `/metadata` of a scope: one JSON object per
    /// instance, as it answered them, except that a relative `BulkDataURI`
    /// is made absolute against the URL that answered.
    pub async fn metadata(&self, id: &InstanceId, token: Option<&str>) -> Result<Vec<serde_json::Value>> {
        let url = match id {
            InstanceId::Study { study_uid } => format!("{}/studies/{study_uid}/metadata", self.base_url),
            InstanceId::Series { study_uid, series_uid } => {
                format!("{}/studies/{study_uid}/series/{series_uid}/metadata", self.base_url)
            }
            InstanceId::Instance { study_uid, series_uid, sop_uid } => {
                format!("{}/metadata", self.instance_url(study_uid, series_uid, sop_uid))
            }
        };
        let mut request = BackendRequest::current(RequestKind::Wado);
        let resp = self.get(&url, Some("application/dicom+json"), token, &mut request).await?;
        if resp.status() == reqwest::StatusCode::NO_CONTENT {
            request.complete();
            return Ok(Vec::new());
        }
        // After any redirect: the URL a relative reference is relative to.
        let answered = resp.url().clone();
        let body = request.download(resp.bytes()).await.map_err(|e| {
            request.failed(super::describe(&e));
            anyhow!("WADO-RS metadata body failed: {}", e.without_url())
        })?;
        request.received(body.len());
        request.complete();
        let mut items: Vec<serde_json::Value> = request
            .decode(|| serde_json::from_slice(&body))
            .map_err(|e| anyhow!("WADO-RS metadata is not a JSON array: {e}"))?;
        for item in &mut items {
            absolutize_bulk_uris(item, &answered);
        }
        Ok(items)
    }

    /// Retrieve a scope as DICOM JSON — its `/metadata`, then every bulk data
    /// value it names — each instance converted to Part-10 as its bulk data
    /// is in (`[dicomweb] encoding = "json"`). Several instances are fetched
    /// at once, and handed on in the order of the metadata.
    pub async fn retrieve_json(&self, id: &InstanceId, token: Option<&str>) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let items = self.metadata(id, token).await?;
        let (tx, rx) = mpsc::channel(JSON_INSTANCES_IN_FLIGHT);
        let this = self.clone();
        let token = token.map(String::from);
        tokio::spawn(perf::carry(async move {
            let conversions = futures_util::stream::iter(items)
                .map(|item| {
                    let (this, token) = (this.clone(), token.clone());
                    async move { this.instance_from_json(item, token.as_deref()).await }
                })
                .buffered(JSON_INSTANCES_IN_FLIGHT);
            let mut conversions = std::pin::pin!(conversions);
            while let Some(result) = conversions.next().await {
                perf::handoff();
                if tx.send(result).await.is_err() {
                    return;
                }
            }
            perf::handoff();
        }));
        Ok(rx)
    }

    /// One instance of a JSON retrieve: its bulk data fetched, then the
    /// whole converted to Part-10.
    async fn instance_from_json(&self, value: serde_json::Value, token: Option<&str>) -> Result<InstanceData> {
        use crate::dicomweb::json::{bulk_refs, from_json, BulkPart};
        let mut parts: std::collections::HashMap<String, BulkPart> = std::collections::HashMap::new();
        for r in bulk_refs(&value) {
            if let std::collections::hash_map::Entry::Vacant(slot) = parts.entry(r.uri) {
                let part = self.fetch_bulk(slot.key(), token).await?;
                slot.insert(part);
            }
        }
        tokio::task::spawn_blocking(move || from_json(value, |uri| parts.get(uri).cloned())?.into_instance())
            .await
            .map_err(|e| anyhow!("JSON conversion task failed: {e}"))?
    }

    /// A bulk data value the backend named, as stored. The token goes only to
    /// the backend's own origin, never to a storage host elsewhere.
    async fn fetch_bulk(&self, uri: &str, token: Option<&str>) -> Result<crate::dicomweb::json::BulkPart> {
        let base = reqwest::Url::parse(&format!("{}/", self.base_url))
            .map_err(|e| anyhow!("backend base_url is not a URL: {e}"))?;
        let url = base.join(uri).map_err(|e| anyhow!("BulkDataURI {uri:?} is not a URL: {e}"))?;
        let token = token.filter(|_| url.origin() == base.origin());
        let mut request = BackendRequest::current(RequestKind::Wado);
        let resp = self.get(url.as_str(), Some(ACCEPT_AS_STORED), token, &mut request).await?;
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let body = request.download(resp.bytes()).await.map_err(|e| {
            request.failed(super::describe(&e));
            anyhow!("WADO-RS bulk data body failed: {}", e.without_url())
        })?;
        request.received(body.len());
        request.complete();
        let parts = crate::dicomweb::media::split_multipart(&content_type, body)
            .map_err(|e| anyhow!("WADO-RS bulk data {uri}: {e}"))?;
        let first = parts.first().and_then(|(t, _)| t.clone());
        Ok(crate::dicomweb::json::BulkPart {
            media_type: first.as_ref().map_or("application/octet-stream".to_string(), |t| t.media_type.clone()),
            transfer_syntax: first.and_then(|t| t.transfer_syntax),
            parts: parts.into_iter().map(|(_, data)| data).collect(),
        })
    }

    /// One bulk data element, relayed with the client's `Accept`.
    pub async fn bulkdata(
        &self,
        id: &InstanceUids,
        path: &TagPath,
        accept: Option<&str>,
        token: Option<&str>,
    ) -> Result<reqwest::Response> {
        let url = format!("{}/bulkdata/{path}", self.instance_url(&id.study_uid, &id.series_uid, &id.sop_uid));
        self.relay_get(&url, accept, token).await
    }

    /// Frames of an instance, relayed with the client's `Accept`.
    pub async fn frames(
        &self,
        id: &InstanceUids,
        frames: &[u32],
        accept: Option<&str>,
        token: Option<&str>,
    ) -> Result<reqwest::Response> {
        let list: Vec<String> = frames.iter().map(u32::to_string).collect();
        let url = format!(
            "{}/frames/{}",
            self.instance_url(&id.study_uid, &id.series_uid, &id.sop_uid),
            list.join(",")
        );
        self.relay_get(&url, accept, token).await
    }

    /// `base_url` + `rest`: a `BulkDataURI` the backend gave, which the
    /// gateway's `/metadata` rewrote to point at itself. `rest` starts with
    /// `/` and was checked by the caller; the host is the configured one, so
    /// this reaches nothing but the backend.
    pub async fn relay(&self, rest: &str, accept: Option<&str>, token: Option<&str>) -> Result<reqwest::Response> {
        self.relay_get(&format!("{}{rest}", self.base_url), accept, token).await
    }

    async fn relay_get(&self, url: &str, accept: Option<&str>, token: Option<&str>) -> Result<reqwest::Response> {
        let mut request = BackendRequest::current(RequestKind::Wado);
        let resp = self.get(url, accept, token, &mut request).await?;
        request.complete();
        Ok(resp)
    }

    /// A GET whose failure statuses are the frontend's to answer: 404 and 406
    /// keep their meaning, the rest are the backend failing.
    async fn get(
        &self,
        url: &str,
        accept: Option<&str>,
        token: Option<&str>,
        request: &mut BackendRequest,
    ) -> Result<reqwest::Response> {
        info!(method = "GET", url = %url, "WADO-RS request");
        request.target("GET", &self.base_url, url, &[]);
        let mut req = self.client.get(url);
        if let Some(accept) = accept {
            req = req.header(reqwest::header::ACCEPT, accept);
        }
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = super::retry::send_retrying(req, request)
            .await
            .map_err(|e| super::request_failed("WADO-RS", e))?;
        match resp.status() {
            reqwest::StatusCode::NOT_FOUND => {
                Err(GatewayError::NotFound(format!("the DICOMweb backend has no {}", resp.url().path())).into())
            }
            reqwest::StatusCode::NOT_ACCEPTABLE => {
                let body = resp.text().await.unwrap_or_default();
                Err(GatewayError::NotAcceptable(format!("the DICOMweb backend: {body}")).into())
            }
            _ => {
                super::check_status("WADO-RS", &resp)?;
                Ok(resp)
            }
        }
    }

    fn instance_url(&self, study_uid: &str, series_uid: &str, sop_uid: &str) -> String {
        format!(
            "{}/studies/{}/series/{}/instances/{}",
            self.base_url, study_uid, series_uid, sop_uid
        )
    }

    /// Send the request and check its answer; the body is read from the
    /// returned reader.
    async fn open(&self, url: &str, token: Option<&str>, request: &mut BackendRequest) -> Result<PartReader> {
        info!(method = "GET", url = %url, "WADO-RS request");
        request.target("GET", &self.base_url, url, &[]);

        let mut req = self
            .client
            .get(url)
            .header(
                reqwest::header::ACCEPT,
                "multipart/related; type=\"application/dicom\"",
            );
        if let Some(tok) = token {
            req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {tok}"));
        }
        let resp = super::retry::send_retrying(req, request)
            .await
            .map_err(|e| super::request_failed("WADO-RS", e))?;
        super::check_status("WADO-RS", &resp)?;

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        // Some servers answer a single instance as a bare `application/dicom`
        // body although multipart was asked for: that is the one part.
        let body = if is_bare_dicom(&content_type) {
            PartBody::Single(BytesMut::new())
        } else {
            let boundary = extract_boundary(&content_type).ok_or_else(|| {
                let e = anyhow!("No multipart boundary in WADO-RS Content-Type: {}", content_type);
                request.failed(&e);
                e
            })?;
            PartBody::Multipart(Box::new(IncrementalMultipartParser::new(boundary)))
        };

        Ok(PartReader {
            stream: Box::pin(resp.bytes_stream()),
            body,
            ended: false,
        })
    }

    /// Start a WADO-RS request and spawn a background task that feeds
    /// instances into the returned channel as multipart boundaries arrive.
    async fn retrieve_stream(&self, url: String, token: Option<&str>) -> Result<mpsc::Receiver<Result<InstanceData>>> {
        let mut request = BackendRequest::current(RequestKind::Wado);
        let mut reader = self.open(&url, token, &mut request).await?;

        // Channel depth of 4: the downloader can stay up to 4 instances ahead
        // of the C-STORE sender, hiding download latency behind DIMSE round-trips.
        let (tx, rx) = mpsc::channel(4);
        // Caps the read-ahead in bytes as well as instances, so a series of
        // large objects is not held four deep while the consumer sends.
        let budget = crate::backend::ReadAheadBudget::new();

        // Carries the operation's meter, so the download is timed for it.
        tokio::spawn(perf::carry(async move {
            let mut count = 0usize;
            while let Some(part) = reader.next_part(&mut request).await {
                let item = match part {
                    Ok(data) => {
                        count += 1;
                        parse_part(budget.admit(data).await)
                    }
                    Err(e) => Err(e),
                };
                perf::handoff();
                if tx.send(item).await.is_err() {
                    return; // C-GET handler dropped the receiver
                }
            }
            info!(url = %url, instances = count, "WADO-RS stream complete");
            // Filed before the channel closes, so the operation it belongs to
            // has it by the time it sees the end.
            drop(request);
            perf::handoff();
            drop(tx);
        }));

        Ok(rx)
    }
}

/// A WADO-RS response body, read one part at a time.
struct PartReader {
    stream: std::pin::Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    body: PartBody,
    ended: bool,
}

enum PartBody {
    Multipart(Box<IncrementalMultipartParser>),
    /// A bare `application/dicom` body, collected whole: one part.
    Single(BytesMut),
}

impl PartReader {
    /// The next part's body; `None` once the closing delimiter — or the end of
    /// the response — has been read, or after a stream error.
    async fn next_part(&mut self, request: &mut BackendRequest) -> Option<Result<Bytes>> {
        loop {
            if self.ended {
                return None;
            }
            if let PartBody::Multipart(parser) = &mut self.body {
                match parser.try_extract() {
                    PartResult::Part(data) => return Some(Ok(data)),
                    PartResult::End => {
                        self.ended = true;
                        request.complete();
                        return None;
                    }
                    PartResult::Incomplete => {}
                }
            }
            match request.download(self.stream.next()).await {
                Some(Ok(chunk)) => {
                    request.received(chunk.len());
                    match &mut self.body {
                        PartBody::Multipart(parser) => parser.feed(&chunk),
                        PartBody::Single(buf) => buf.extend_from_slice(&chunk),
                    }
                }
                Some(Err(e)) => {
                    self.ended = true;
                    request.failed(super::describe(&e));
                    return Some(Err(anyhow!("WADO-RS stream error: {}", e.without_url())));
                }
                // HTTP stream ended without a closing delimiter — treat as complete.
                None => {
                    self.ended = true;
                    request.complete();
                    return match &mut self.body {
                        PartBody::Single(buf) if !buf.is_empty() => Some(Ok(std::mem::take(buf).freeze())),
                        _ => None,
                    };
                }
            }
        }
    }
}

// ── Incremental multipart parser ──────────────────────────────────────────────

/// Largest `Content-Length` taken at its word when reserving buffer space.
/// The header comes from the remote server; a bigger part still parses, it
/// just grows the buffer as it arrives instead of in one allocation.
const MAX_PART_RESERVE: usize = 1 << 30;

enum PartResult {
    /// A complete part body, handed out without copying it from the buffer.
    Part(Bytes),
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
    /// A part's body is split off this buffer and frozen, so it leaves the
    /// parser without a copy — a multi-hundred-megabyte RT Dose is then held
    /// once, not twice.
    buf: BytesMut,
    /// Cap on space reserved from a part's `Content-Length`
    /// ([`MAX_PART_RESERVE`]; lower in tests).
    max_reserve: usize,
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
            buf: BytesMut::new(),
            max_reserve: MAX_PART_RESERVE,
            past_first_boundary: false,
            body_scanned: 0,
        }
    }

    /// Make room for the rest of a part whose headers announce its length.
    ///
    /// The body then arrives into one allocation of about its own size.
    /// Growing by doubling instead would copy it repeatedly while it downloads,
    /// and the frozen part would keep the doubled capacity alive for as long as
    /// it is being sent on.
    fn reserve_part(&mut self, body_start: usize, body_len: usize) {
        // The body, its trailing CRLF, and the next delimiter with its suffix.
        let wanted = body_start + body_len.min(self.max_reserve) + 2 + self.delim.len() + 2;
        if let Some(additional) = wanted.checked_sub(self.buf.len()) {
            self.buf.reserve(additional);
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
                    self.buf.advance(len - keep);
                }
                return PartResult::Incomplete;
            };
            self.buf.advance(d_off);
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
        if let Some(body_len) = content_length(&self.buf[header_start..body_start]) {
            self.reserve_part(body_start, body_len);
        }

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

        // Split off everything up to the next boundary, so the buffer starts
        // there, and narrow the split-off piece to the body — no bytes move.
        let mut part = self.buf.split_to(raw_end);
        part.advance(body_start);
        part.truncate(body_end - body_start);

        PartResult::Part(part.freeze())
    }
}

// ── Shared helpers ────────────────────────────────────────────────────────────

/// The `Content-Length` a multipart part declares in its header block.
fn content_length(headers: &[u8]) -> Option<usize> {
    std::str::from_utf8(headers).ok()?.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            value.trim().parse().ok()
        } else {
            None
        }
    })
}

/// Resolve every relative `BulkDataURI` in `value` against `base`, the URL
/// of the metadata request (RFC 3986 §5). Absolute ones stay as they are.
/// Without this, fetching one would resolve it against the configured base
/// instead, and a client of the gateway's own `/metadata` would resolve it
/// against the gateway, where it names nothing.
fn absolutize_bulk_uris(value: &mut serde_json::Value, base: &reqwest::Url) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if key == "BulkDataURI"
                    && let serde_json::Value::String(uri) = v
                {
                    if reqwest::Url::parse(uri).is_err()
                        && let Ok(absolute) = base.join(uri)
                    {
                        *uri = absolute.into();
                    }
                } else {
                    absolutize_bulk_uris(v, base);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(|item| absolutize_bulk_uris(item, base)),
        _ => {}
    }
}

/// The `boundary` parameter of a Content-Type; parameter names are
/// case-insensitive (RFC 2045).
fn extract_boundary(content_type: &str) -> Option<&str> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("boundary")
            .then(|| value.trim().trim_matches('"'))
            .filter(|b| !b.is_empty())
    })
}

/// Whether a Content-Type is a bare `application/dicom`, not multipart.
fn is_bare_dicom(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/dicom"))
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
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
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

    /// A server answering a single instance as bare `application/dicom`, on
    /// both the streamed and the parallel-fetch path.
    #[tokio::test]
    async fn a_bare_application_dicom_answer_is_one_instance() {
        let server = MockServer::start().await;
        let sop_uid = "1.2.840.99999.7";
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(make_dicom_part("1.2.840.10008.5.1.4.1.1.2", sop_uid), "application/dicom"),
            )
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        let mut rx = client.retrieve_instance("S1", "SE1", "I1", None).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().sop_instance_uid, sop_uid);
        assert!(rx.recv().await.is_none());

        let request = BackendRequest::current(RequestKind::Wado);
        let instance = client.fetch_instance("S1", "SE1", "I1", None, request).await.unwrap();
        assert_eq!(instance.sop_instance_uid, sop_uid);
    }

    #[test]
    fn relative_bulk_data_uris_resolve_against_the_metadata_url() {
        let base = reqwest::Url::parse("https://pacs.example.org/dw/studies/1/series/2/metadata").unwrap();
        let mut item = serde_json::json!({
            "7FE00010": {"vr": "OW", "BulkDataURI": "instances/3/bulk/7FE00010"},
            "00091010": {"vr": "OB", "BulkDataURI": "/blobs/42"},
            "00091011": {"vr": "OB", "BulkDataURI": "https://storage.example.com/blob/9"},
            "00400275": {"vr": "SQ", "Value": [{"00091012": {"vr": "OB", "BulkDataURI": "../x"}}]}
        });
        absolutize_bulk_uris(&mut item, &base);
        assert_eq!(item["7FE00010"]["BulkDataURI"], "https://pacs.example.org/dw/studies/1/series/2/instances/3/bulk/7FE00010");
        assert_eq!(item["00091010"]["BulkDataURI"], "https://pacs.example.org/blobs/42");
        assert_eq!(item["00091011"]["BulkDataURI"], "https://storage.example.com/blob/9", "absolute stays");
        assert_eq!(item["00400275"]["Value"][0]["00091012"]["BulkDataURI"], "https://pacs.example.org/dw/studies/1/series/x");
    }

    #[test]
    fn boundary_parameter_is_found_however_it_is_written() {
        for ct in [
            "multipart/related; type=\"application/dicom\"; boundary=abc",
            "multipart/related; type=\"application/dicom\"; boundary=\"abc\"",
            "multipart/related;BOUNDARY=abc;type=\"application/dicom\"",
            "multipart/related; boundary = abc",
        ] {
            assert_eq!(extract_boundary(ct), Some("abc"), "{ct}");
        }
        assert_eq!(extract_boundary("multipart/related; type=\"application/dicom\""), None);
        assert_eq!(extract_boundary("multipart/related; boundary=\"\""), None);
        assert!(is_bare_dicom("Application/DICOM; transfer-syntax=1.2.840.10008.1.2.1"));
        assert!(!is_bare_dicom("multipart/related; type=\"application/dicom\""));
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
                    PartResult::Part(p) => parts.push(p.to_vec()),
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

    /// The extracted body is a view into the parser's buffer, not a copy.
    #[test]
    fn parser_hands_out_parts_without_copying() {
        let boundary = "nocopy_bnd";
        let payload = b"payload that must not be copied".to_vec();
        let body = make_multipart_body(boundary, std::slice::from_ref(&payload));
        let body_offset = format!("--{}\r\nContent-Type: application/dicom\r\n\r\n", boundary).len();

        let mut parser = IncrementalMultipartParser::new(boundary);
        parser.feed(&body);
        let base = parser.buf.as_ptr();
        let PartResult::Part(part) = parser.try_extract() else { panic!("part expected") };
        assert_eq!(&part[..], &payload[..]);
        assert_eq!(part.as_ptr(), base.wrapping_add(body_offset), "the part must point into the buffer");
    }

    /// A declared `Content-Length` makes room for the whole body as soon as
    /// the part headers are in, so it downloads into a single allocation.
    #[test]
    fn content_length_reserves_the_body_up_front() {
        let len = 4 * 1024 * 1024;
        let head = format!("--b\r\nContent-Type: application/dicom\r\nContent-Length: {len}\r\n\r\n");
        let mut parser = IncrementalMultipartParser::new("b");
        parser.feed(head.as_bytes());
        parser.feed(b"first body bytes");
        assert!(matches!(parser.try_extract(), PartResult::Incomplete));
        assert!(parser.buf.capacity() >= len, "capacity {}", parser.buf.capacity());
    }

    #[test]
    fn an_absurd_content_length_is_not_reserved() {
        let head = "--b\r\ncontent-length: 1000000000000000\r\n\r\nx";
        let mut parser = IncrementalMultipartParser::new("b");
        parser.max_reserve = 1 << 20;
        parser.feed(head.as_bytes());
        assert!(matches!(parser.try_extract(), PartResult::Incomplete));
        assert!(parser.buf.capacity() <= 2 << 20, "capacity {}", parser.buf.capacity());
    }

    #[test]
    fn content_length_is_read_case_insensitively() {
        assert_eq!(content_length(b"Content-Type: application/dicom\r\nCONTENT-LENGTH: 42\r\n\r\n"), Some(42));
        assert_eq!(content_length(b"Content-Type: application/dicom\r\n\r\n"), None);
        assert_eq!(content_length(b"Content-Length: many\r\n\r\n"), None);
    }

    #[tokio::test]
    async fn retrieve_retries_a_busy_server() {
        let server = MockServer::start().await;
        let boundary = "busy_boundary";
        let body = make_multipart_body(boundary, &[make_dicom_part("1.2.840.10008.5.1.4.1.1.2", "1.2.3.9")]);
        let ct = format!("multipart/related; type=\"application/dicom\"; boundary={}", boundary);
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, &ct))
            .with_priority(2)
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        let mut rx = client.retrieve_instance("S1", "SE1", "I1", None).await.unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().sop_instance_uid, "1.2.3.9");
    }

    #[tokio::test]
    async fn a_server_still_busy_after_retrying_is_reported_busy() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/studies/S1/series/SE1/instances/I1"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .mount(&server)
            .await;

        let client = WadoClient::new(&test_cfg(server.uri()));
        let err = client.retrieve_instance("S1", "SE1", "I1", None).await.unwrap_err();
        assert!(
            matches!(err.downcast_ref(), Some(crate::error::GatewayError::BackendBusy(_))),
            "{err:#}"
        );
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
