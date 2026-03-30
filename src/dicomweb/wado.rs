//! WADO-RS async client for retrieving DICOM instances.
//!
//! Used by the C-GET handler to fetch instances from the DICOMWeb server and
//! send them back to the SCU as C-STORE sub-operations.

use anyhow::{anyhow, Result};
use dicom_object::{FileDicomObject, InMemDicomObject};
use tracing::info;

use crate::config::DicomWebConfig;

// ── Public types ──────────────────────────────────────────────────────────────

/// A single DICOM instance retrieved from WADO-RS.
pub struct WadoInstance {
    pub sop_class_uid: String,
    pub sop_instance_uid: String,
    /// Transfer syntax from the WADO-RS file meta; available for future transcoding decisions.
    #[allow(dead_code)]
    pub transfer_syntax_uid: String,
    pub object: InMemDicomObject,
}

/// Async WADO-RS client.
#[derive(Clone)]
pub struct WadoClient {
    base_url: String,
    client: reqwest::Client,
}

impl WadoClient {
    pub fn new(cfg: &DicomWebConfig) -> Self {
        let client = reqwest::ClientBuilder::new()
            .use_rustls_tls()
            .build()
            .expect("Failed to build WADO-RS HTTP client");
        Self {
            base_url: cfg.base_url.trim_end_matches('/').to_string(),
            client,
        }
    }

    /// Retrieve all instances in a study.
    pub async fn retrieve_study(&self, study_uid: &str) -> Result<Vec<WadoInstance>> {
        let url = format!("{}/studies/{}", self.base_url, study_uid);
        self.retrieve(&url).await
    }

    /// Retrieve all instances in a series.
    pub async fn retrieve_series(
        &self,
        study_uid: &str,
        series_uid: &str,
    ) -> Result<Vec<WadoInstance>> {
        let url = format!(
            "{}/studies/{}/series/{}",
            self.base_url, study_uid, series_uid
        );
        self.retrieve(&url).await
    }

    /// Retrieve a single instance.
    pub async fn retrieve_instance(
        &self,
        study_uid: &str,
        series_uid: &str,
        sop_uid: &str,
    ) -> Result<Vec<WadoInstance>> {
        let url = format!(
            "{}/studies/{}/series/{}/instances/{}",
            self.base_url, study_uid, series_uid, sop_uid
        );
        self.retrieve(&url).await
    }

    async fn retrieve(&self, url: &str) -> Result<Vec<WadoInstance>> {
        info!(method = "GET", url = url, "WADO-RS request");

        let resp = self
            .client
            .get(url)
            .header(
                reqwest::header::ACCEPT,
                "multipart/related; type=\"application/dicom\"",
            )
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

        let body = resp
            .bytes()
            .await
            .map_err(|e| anyhow!("Failed to read WADO-RS body: {}", e))?;

        let parts = split_multipart(&boundary, &body);
        info!(
            url = url,
            instances = parts.len(),
            "WADO-RS response: {} instance(s)",
            parts.len()
        );

        parts.into_iter().map(|p| parse_dicom_part(&p)).collect()
    }
}

// ── Multipart parsing ─────────────────────────────────────────────────────────

fn extract_boundary(content_type: &str) -> Option<&str> {
    content_type.split(';').find_map(|part| {
        part.trim()
            .strip_prefix("boundary=")
            .map(|b| b.trim_matches('"'))
    })
}

/// Split a `multipart/related` body into raw part bodies (headers stripped).
fn split_multipart(boundary: &str, body: &[u8]) -> Vec<Vec<u8>> {
    let delim = format!("--{}", boundary);
    let delim = delim.as_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;

    while pos < body.len() {
        // Find the next boundary delimiter
        let Some(d_off) = find_bytes(&body[pos..], delim) else {
            break;
        };
        let after_delim = pos + d_off + delim.len();

        // Closing delimiter (--boundary--)?
        if body.get(after_delim..after_delim + 2) == Some(b"--") {
            break;
        }

        // Skip CRLF (or bare LF) after the delimiter line
        let header_start = if body.get(after_delim..after_delim + 2) == Some(b"\r\n") {
            after_delim + 2
        } else if body.get(after_delim) == Some(&b'\n') {
            after_delim + 1
        } else {
            after_delim
        };

        // Find header/body separator (\r\n\r\n or \n\n)
        let rest = &body[header_start..];
        let body_start = if let Some(off) = find_bytes(rest, b"\r\n\r\n") {
            header_start + off + 4
        } else if let Some(off) = find_bytes(rest, b"\n\n") {
            header_start + off + 2
        } else {
            break;
        };

        // Locate the next delimiter to determine where this part's body ends
        let body_search = &body[body_start..];
        let Some(next_d) = find_bytes(body_search, delim) else {
            // No further delimiter — consume everything as the final part
            parts.push(body_search.to_vec());
            break;
        };

        let raw_end = body_start + next_d;
        // Strip trailing CRLF (or LF) that precedes the next delimiter
        let body_end = if raw_end >= 2 && &body[raw_end - 2..raw_end] == b"\r\n" {
            raw_end - 2
        } else if raw_end >= 1 && body[raw_end - 1] == b'\n' {
            raw_end - 1
        } else {
            raw_end
        };

        parts.push(body[body_start..body_end].to_vec());
        pos = raw_end;
    }

    parts
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ── DICOM PS3.10 parsing ──────────────────────────────────────────────────────

fn parse_dicom_part(data: &[u8]) -> Result<WadoInstance> {
    let cursor = std::io::Cursor::new(data);
    let file_obj: FileDicomObject<InMemDicomObject> = dicom_object::from_reader(cursor)
        .map_err(|e| anyhow!("Failed to parse DICOM instance from WADO-RS part: {}", e))?;

    let meta = file_obj.meta();
    let sop_class_uid = meta
        .media_storage_sop_class_uid
        .trim_end_matches('\0')
        .to_string();
    let sop_instance_uid = meta
        .media_storage_sop_instance_uid
        .trim_end_matches('\0')
        .to_string();
    let transfer_syntax_uid = meta.transfer_syntax.trim_end_matches('\0').to_string();
    let object = file_obj.into_inner();

    Ok(WadoInstance {
        sop_class_uid,
        sop_instance_uid,
        transfer_syntax_uid,
        object,
    })
}
