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
//! The Associations tab's HTTP half: inbound DICOMweb and FHIR requests and
//! what their headers negotiated.
//!
//! Polled by the tab while it is open rather than pushed through the live
//! feed: a viewer opening a study sends hundreds of requests, which every open
//! page would otherwise receive every second whatever tab it shows.

use std::time::Instant;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;

use super::{
    assoc_routes::transfer_syntax_name,
    server::{AdminState, ApiError},
};
use crate::tui::http_requests::{HttpRequestEnd, HttpRequestRecord};

/// Rows listed; the log itself holds more.
const MAX_ROWS: usize = 200;

#[derive(Debug, Serialize)]
pub(super) struct HttpRequestListDto {
    open: usize,
    finished: usize,
    /// Newest first, at most [`MAX_ROWS`].
    requests: Vec<HttpRequestRowDto>,
}

#[derive(Debug, Serialize)]
struct HttpRequestRowDto {
    id: u64,
    method: String,
    kind: &'static str,
    path: String,
    peer_addr: String,
    user_agent: Option<String>,
    status: Option<u16>,
    /// `handling`, `sending`, `complete`, `aborted` or `failed`.
    state: &'static str,
    /// Open so far, or in total once finished.
    duration_ms: u64,
    ended_ago_ms: Option<u64>,
    bytes: u64,
}

#[derive(Debug, Serialize)]
pub(super) struct HttpRequestDetailDto {
    #[serde(flatten)]
    row: HttpRequestRowDto,
    version: &'static str,
    query: Vec<QueryParamDto>,
    authorization: Option<String>,
    /// Until the response headers were ready.
    headers_ms: Option<u64>,
    request_headers: Vec<HeaderDto>,
    response_headers: Vec<HeaderDto>,
    /// What the client asked for, from `Accept`.
    accept: Vec<MediaRangeDto>,
    /// What a STOW-RS client sent, from the request's `Content-Type`.
    request_content: Option<MediaRangeDto>,
    /// What the gateway answered with.
    response_content: Option<MediaRangeDto>,
}

#[derive(Debug, Serialize)]
struct QueryParamDto {
    name: String,
    /// `None` where the value is withheld.
    value: Option<String>,
}

#[derive(Debug, Serialize)]
struct HeaderDto {
    name: &'static str,
    value: String,
}

#[derive(Debug, Serialize, PartialEq)]
struct MediaRangeDto {
    media_type: String,
    /// A multipart's `type` parameter, e.g. `application/dicom`.
    part_type: Option<String>,
    transfer_syntax: Option<String>,
    transfer_syntax_name: Option<String>,
    q: Option<String>,
}

/// `GET /api/http-requests`
pub(super) async fn api_http_requests(State(state): State<AdminState>) -> Json<HttpRequestListDto> {
    let now = Instant::now();
    let entries = state.gateway.http_requests.lock_pruned(now);
    let open = entries.iter().filter(|r| r.ended.is_none()).count();
    Json(HttpRequestListDto {
        open,
        finished: entries.len() - open,
        requests: entries.iter().rev().take(MAX_ROWS).map(|r| row_dto(r, now)).collect(),
    })
}

/// `GET /api/http-requests/{id}`: a request still in the log.
pub(super) async fn api_http_request(
    State(state): State<AdminState>,
    Path(id): Path<u64>,
) -> Result<Json<HttpRequestDetailDto>, ApiError> {
    let now = Instant::now();
    let entries = state.gateway.http_requests.lock_pruned(now);
    let r = entries
        .binary_search_by_key(&id, |r| r.id)
        .ok()
        .map(|pos| &entries[pos])
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "request no longer listed"))?;

    let req = &r.request;
    let request_header = |name| req.request_headers.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
    let response_header = |name| r.response_headers.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
    Ok(Json(HttpRequestDetailDto {
        row: row_dto(r, now),
        version: req.version,
        query: req
            .query
            .iter()
            .map(|(name, value)| QueryParamDto { name: name.clone(), value: value.clone() })
            .collect(),
        authorization: req.authorization.clone(),
        headers_ms: r.responded.map(|at| at.saturating_duration_since(r.started).as_millis() as u64),
        request_headers: headers_dto(&req.request_headers),
        response_headers: headers_dto(&r.response_headers),
        accept: request_header("accept").map(media_ranges).unwrap_or_default(),
        request_content: request_header("content-type").and_then(|v| media_ranges(v).into_iter().next()),
        response_content: response_header("content-type").and_then(|v| media_ranges(v).into_iter().next()),
    }))
}

fn row_dto(r: &HttpRequestRecord, now: Instant) -> HttpRequestRowDto {
    let req = &r.request;
    let (state, duration, ended_ago) = match r.ended {
        Some((at, end)) => {
            let state = match end {
                HttpRequestEnd::Complete => "complete",
                HttpRequestEnd::Aborted => "aborted",
                HttpRequestEnd::Failed => "failed",
            };
            (state, at.saturating_duration_since(r.started), Some(now.saturating_duration_since(at)))
        }
        None => {
            let state = if r.responded.is_some() { "sending" } else { "handling" };
            (state, now.saturating_duration_since(r.started), None)
        }
    };
    HttpRequestRowDto {
        id: r.id,
        method: req.method.clone(),
        kind: req.kind,
        path: req.path.clone(),
        peer_addr: req.peer_addr.clone(),
        user_agent: req
            .request_headers
            .iter()
            .find(|(n, _)| *n == "user-agent")
            .map(|(_, v)| v.clone()),
        status: r.status,
        state,
        duration_ms: duration.as_millis() as u64,
        ended_ago_ms: ended_ago.map(|d| d.as_millis() as u64),
        bytes: r.bytes(),
    }
}

fn headers_dto(headers: &[(&'static str, String)]) -> Vec<HeaderDto> {
    headers.iter().map(|(name, value)| HeaderDto { name, value: value.clone() }).collect()
}

/// An `Accept` or `Content-Type` value as media ranges with the parameters
/// DICOMweb negotiates on. Quoted commas are not expected in either.
fn media_ranges(value: &str) -> Vec<MediaRangeDto> {
    value
        .split(',')
        .filter_map(|range| {
            let mut parts = range.split(';');
            let media_type = parts.next()?.trim();
            if media_type.is_empty() {
                return None;
            }
            let mut dto = MediaRangeDto {
                media_type: media_type.to_string(),
                part_type: None,
                transfer_syntax: None,
                transfer_syntax_name: None,
                q: None,
            };
            for param in parts {
                let Some((key, val)) = param.split_once('=') else { continue };
                let val = val.trim().trim_matches('"').to_string();
                match key.trim().to_ascii_lowercase().as_str() {
                    "type" => dto.part_type = Some(val),
                    "transfer-syntax" => {
                        let name = transfer_syntax_name(&val);
                        dto.transfer_syntax_name = (!name.is_empty()).then_some(name);
                        dto.transfer_syntax = Some(val);
                    }
                    "q" => dto.q = Some(val),
                    _ => {}
                }
            }
            Some(dto)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_lists_parse_into_media_ranges() {
        let ranges = media_ranges(
            "multipart/related; type=\"application/dicom\"; transfer-syntax=1.2.840.10008.1.2.4.90, \
             multipart/related; type=\"application/dicom\"; transfer-syntax=*; q=0.5, */*",
        );
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0].media_type, "multipart/related");
        assert_eq!(ranges[0].part_type.as_deref(), Some("application/dicom"));
        assert_eq!(ranges[0].transfer_syntax.as_deref(), Some("1.2.840.10008.1.2.4.90"));
        assert!(ranges[0].transfer_syntax_name.is_some(), "a known transfer syntax is named");
        assert_eq!((ranges[1].transfer_syntax.as_deref(), ranges[1].transfer_syntax_name.as_deref()), (Some("*"), None));
        assert_eq!(ranges[1].q.as_deref(), Some("0.5"));
        assert_eq!(ranges[2].media_type, "*/*");
    }
}
