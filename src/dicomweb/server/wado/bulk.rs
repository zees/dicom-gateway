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
//! WADO-RS metadata, bulk data and frames (PS3.18 §10.4), plan 28.
//!
//! What browser viewers load: a series' `/metadata` first, then the frames or
//! bulk data of each instance.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, Path, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures_util::{stream, StreamExt};
use tracing::{error, info, warn};

use crate::{
    audit::context::{InstanceIds, Parties, TransferAudit},
    backend::{track_relay, BulkResponse, InstanceId, InstanceUids, Payload},
    dicomweb::json::{BulkUris, TagPath},
    dicomweb::media::{accepts_json, negotiate_bulk, BulkFraming},
    dicomweb::part10_read::BulkValue,
    dicomweb::server::{auth::{audit_parties, AuthToken, VerifiedIdentity}, perf::meter_of},
    error::GatewayError,
    perf::OpMeter,
    AppState,
};

const BOUNDARY: &str = "DICOMwebGatewayBoundary";

/// Explicit VR Little Endian: what native bulk data is labelled as.
const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

/// The scheme of the listener a request arrived on, set by the server's run
/// loop; plain HTTP where it is absent (tests).
#[derive(Clone, Copy)]
pub struct ListenerScheme(pub &'static str);

/// The normalised mount path of the DICOMweb routes.
#[derive(Clone)]
pub struct MountPath(pub String);

// ─── Bulk data URI base (B2) ─────────────────────────────────────────────────

/// Where `BulkDataURI`s point: `public_url` when configured, otherwise the
/// listener's scheme, the request's `Host` and the mount path. A `Host` that
/// is not `host[:port]` is refused, so nothing unchecked is reflected.
pub(crate) fn bulk_uris(
    state: &AppState,
    headers: &HeaderMap,
    uri: &Uri,
    scheme: Option<Extension<ListenerScheme>>,
    mount: &MountPath,
) -> Result<BulkUris, BadHost> {
    if let Some(public) = &state.public_url {
        return Ok(BulkUris::new(public.clone()));
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| uri.authority().map(|a| a.to_string()));
    let Some(host) = host.filter(|h| valid_host(h)) else {
        return Err(BadHost);
    };
    let scheme = scheme.map_or("http", |Extension(ListenerScheme(s))| s);
    Ok(BulkUris::new(format!("{scheme}://{host}{}", mount.0)))
}

/// A request whose `Host` cannot be the base of a URI.
pub(crate) struct BadHost;

impl IntoResponse for BadHost {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, "Missing or malformed Host header\n").into_response()
    }
}

/// `host[:port]`: a DNS name or IPv4 address, or a bracketed IPv6 address.
fn valid_host(value: &str) -> bool {
    let (host_ok, port) = if let Some(rest) = value.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else { return false };
        let port = match after {
            "" => None,
            after => match after.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        (ip.parse::<std::net::Ipv6Addr>().is_ok(), port)
    } else {
        let (host, port) = match value.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (value, None),
        };
        let ok = !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        (ok, port)
    };
    host_ok && port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.parse::<u16>().is_ok())
}

// ─── /metadata ───────────────────────────────────────────────────────────────

/// Stream the scope's metadata as one JSON array.
///
/// The status is committed once the first instance is ready (none → 204,
/// an error → its status). After that a failure can only truncate the body:
/// the array is left without its `]`, so the client sees invalid JSON rather
/// than a silently short array.
#[allow(clippy::too_many_arguments)]
async fn metadata_response(
    state: Arc<AppState>,
    headers: HeaderMap,
    uri: Uri,
    scheme: Option<Extension<ListenerScheme>>,
    mount: MountPath,
    token: Option<String>,
    id: InstanceId,
    meter: OpMeter,
    audit: Option<Parties>,
) -> Response {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    if !accepts_json(accept) {
        return (StatusCode::NOT_ACCEPTABLE, "WADO-RS metadata is available as application/dicom+json only\n")
            .into_response();
    }
    let uris = match bulk_uris(&state, &headers, &uri, scheme, &mount) {
        Ok(uris) => uris,
        Err(bad) => return bad.into_response(),
    };
    meter.scope_id(&id);
    // Metadata is the instances' attributes: recorded as their transfer,
    // one dataset at a time, complete with the closing `]`.
    let (found, relayed) = track_relay(meter.backend(state.backend.metadata(&id, token.as_deref(), &uris))).await;
    let audit = audit.map(|parties| parties.outbound(None));
    let failed = |audit: &Option<TransferAudit>| {
        if let Some(audit) = audit {
            audit.add(&InstanceIds::study(study_of(&id)), "", Some(false), relayed.then_some(false));
            audit.complete();
        }
    };
    let mut rx = match found {
        Ok(rx) => rx,
        Err(e) => {
            error!(error = %e, "WADO-RS metadata failed");
            failed(&audit);
            return GatewayError::from_backend(e, state.backend.is_relay()).into_response();
        }
    };
    let first = match meter.backend(rx.recv()).await {
        None => return StatusCode::NO_CONTENT.into_response(),
        Some(Err(e)) => {
            error!(error = %e, "WADO-RS metadata failed");
            failed(&audit);
            return GatewayError::from_backend(e, state.backend.is_relay()).into_response();
        }
        Some(Ok(json)) => json,
    };

    let item = move |json: &serde_json::Value, meter: &OpMeter, audit: &Option<TransferAudit>, lead: &'static [u8]| -> Bytes {
        let uid = |tag: &str| json[tag]["Value"][0].as_str().unwrap_or_default().to_string();
        meter.instance(&uid("00080016"), &uid("00080018"));
        if let Some(audit) = audit {
            audit.add(&InstanceIds::from_json(json), &uid("00080016"), Some(true), relayed.then_some(true));
        }
        let mut out = lead.to_vec();
        serde_json::to_writer(&mut out, json).expect("a JSON value serialises");
        Bytes::from(out)
    };
    let head = item(&first, &meter, &audit, b"[");
    let rest = stream::unfold(Some((rx, meter, audit)), move |st| async move {
        let (mut rx, meter, audit) = st?;
        match meter.backend(rx.recv()).await {
            Some(Ok(json)) => {
                let chunk = item(&json, &meter, &audit, b",");
                Some((Ok::<_, std::io::Error>(chunk), Some((rx, meter, audit))))
            }
            Some(Err(e)) => {
                error!(error = %e, "WADO-RS metadata stream error; truncating response");
                meter.fail();
                None
            }
            None => {
                if let Some(audit) = &audit {
                    audit.complete();
                }
                Some((Ok(Bytes::from_static(b"]")), None))
            }
        }
    });
    let body = stream::iter([Ok(head)]).chain(rest);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/dicom+json")
        .body(Body::from_stream(body))
        .expect("static response parts are valid")
}

fn token_of(auth: &Option<AuthToken>) -> Option<String> {
    auth.as_ref().map(|t| t.0.clone())
}

fn study_of(id: &InstanceId) -> &str {
    match id {
        InstanceId::Study { study_uid } | InstanceId::Series { study_uid, .. } | InstanceId::Instance { study_uid, .. } => {
            study_uid
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn metadata_study(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Extension(mount): Extension<MountPath>,
    identity: Option<Extension<VerifiedIdentity>>,
    scheme: Option<Extension<ListenerScheme>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    uri: Uri,
    Path(study_uid): Path<String>,
) -> Response {
    info!(study_uid = %study_uid, "WADO-RS: study metadata");
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let id = InstanceId::Study { study_uid };
    metadata_response(state, headers, uri, scheme, mount, token, id, meter_of(meter), audit).await
}

#[allow(clippy::too_many_arguments)]
pub async fn metadata_series(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Extension(mount): Extension<MountPath>,
    identity: Option<Extension<VerifiedIdentity>>,
    scheme: Option<Extension<ListenerScheme>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    uri: Uri,
    Path((study_uid, series_uid)): Path<(String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, "WADO-RS: series metadata");
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let id = InstanceId::Series { study_uid, series_uid };
    metadata_response(state, headers, uri, scheme, mount, token, id, meter_of(meter), audit).await
}

#[allow(clippy::too_many_arguments)]
pub async fn metadata_instance(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    Extension(mount): Extension<MountPath>,
    identity: Option<Extension<VerifiedIdentity>>,
    scheme: Option<Extension<ListenerScheme>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    uri: Uri,
    Path((study_uid, series_uid, sop_uid)): Path<(String, String, String)>,
) -> Response {
    info!(study_uid = %study_uid, series_uid = %series_uid, sop_uid = %sop_uid, "WADO-RS: instance metadata");
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let id = InstanceId::Instance { study_uid, series_uid, sop_uid };
    metadata_response(state, headers, uri, scheme, mount, token, id, meter_of(meter), audit).await
}

/// Record one bulk data, frames or relayed request: one instance of
/// `study_uid`, its class unknown, delivered when the response is a
/// success, with a backend leg when the relayed server was asked.
fn audit_bulk(audit: Option<Parties>, study_uid: &str, ok: bool, relayed: bool) {
    if let Some(parties) = audit {
        let transfer = parties.outbound(None);
        transfer.add(&InstanceIds::study(study_uid), "", Some(ok), relayed.then_some(ok));
        transfer.complete();
    }
}

fn bulk_ok(result: &anyhow::Result<BulkResponse>) -> bool {
    match result {
        Ok(BulkResponse::Parts(_)) => true,
        Ok(BulkResponse::Relayed(resp)) => resp.status().is_success(),
        Err(_) => false,
    }
}

// ─── Bulk data and frames ────────────────────────────────────────────────────

/// Send what a backend answered: parts read from a file are negotiated
/// against `Accept`, a relayed answer is passed through.
fn bulk_response(result: anyhow::Result<BulkResponse>, accept: Option<&str>, relay: bool, meter: &OpMeter) -> Response {
    match result {
        Ok(BulkResponse::Parts(value)) => parts_response(value, accept, meter),
        Ok(BulkResponse::Relayed(resp)) => relayed(resp),
        Err(e) => {
            let e = GatewayError::from_backend(e, relay);
            if matches!(e, GatewayError::NotFound(_)) {
                info!(error = %e, "WADO-RS bulk data not found");
            } else {
                error!(error = %e, "WADO-RS bulk data failed");
            }
            e.into_response()
        }
    }
}

/// A DICOMweb backend's answer, status and `Content-Type` kept.
fn relayed(resp: reqwest::Response) -> Response {
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH, header::CONTENT_LOCATION] {
        if let Some(value) = resp.headers().get(name.as_str()).and_then(|v| v.to_str().ok()) {
            builder = builder.header(name, value);
        }
    }
    let body = resp.bytes_stream().map(|chunk| chunk.map_err(std::io::Error::other));
    builder.body(Body::from_stream(body)).expect("relayed headers are valid")
}

fn parts_response(value: BulkValue, accept: Option<&str>, meter: &OpMeter) -> Response {
    let ts = if value.native { EXPLICIT_VR_LE } else { value.transfer_syntax.as_str() };
    let Some((framing, label)) = negotiate_bulk(accept, value.media_type, ts, value.native) else {
        let msg = if value.native {
            "The data is application/octet-stream; ask for multipart/related; type=\"application/octet-stream\"\n".to_string()
        } else {
            format!(
                "The data is stored as {} (transfer syntax {}), and the gateway does not transcode; \
                 ask for multipart/related; type=\"{}\" or transfer-syntax=*\n",
                value.media_type, value.transfer_syntax, value.media_type
            )
        };
        return (StatusCode::NOT_ACCEPTABLE, msg).into_response();
    };
    if framing == BulkFraming::Single && value.parts.len() > 1 {
        return (
            StatusCode::NOT_ACCEPTABLE,
            "Several frames can only be sent as multipart/related\n",
        )
            .into_response();
    }
    meter.instances(1);
    let part_type = format!("{label}; transfer-syntax={ts}");
    let BulkValue { parts, guard, .. } = value;
    let pieces = |part: Vec<Payload>| stream::iter(part).flat_map(|p| p.stream());
    let (content_type, body): (String, futures_util::stream::BoxStream<'static, std::io::Result<Bytes>>) = match framing {
        BulkFraming::Single => {
            let part = parts.into_iter().next().unwrap_or_default();
            (part_type, pieces(part).boxed())
        }
        BulkFraming::Multipart => {
            let head_type = part_type.clone();
            let body = stream::iter(parts)
                .flat_map(move |part| {
                    let len: u64 = part.iter().map(Payload::len).sum();
                    let head = format!("--{BOUNDARY}\r\nContent-Type: {head_type}\r\nContent-Length: {len}\r\n\r\n");
                    stream::iter([Ok(Bytes::from(head))])
                        .chain(pieces(part))
                        .chain(stream::iter([Ok(Bytes::from_static(b"\r\n"))]))
                })
                .chain(stream::iter([Ok(Bytes::from(format!("--{BOUNDARY}--\r\n")))]));
            (
                format!("multipart/related; type=\"{label}\"; transfer-syntax={ts}; boundary=\"{BOUNDARY}\""),
                body.boxed(),
            )
        }
    };
    // The guard lives in the closure, which is dropped after the stream and
    // with it the parts' open files.
    let meter = meter.clone();
    let body = body.map(move |chunk| {
        let _ = &guard;
        if chunk.is_err() {
            warn!("WADO-RS bulk data read failed; truncating response");
            meter.fail();
        }
        chunk
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from_stream(body))
        .expect("static response parts are valid")
}

fn accept_of(headers: &HeaderMap) -> Option<String> {
    headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).map(str::to_string)
}

/// `GET …/instances/{sop}/bulkdata/{*path}`
#[allow(clippy::too_many_arguments)]
pub async fn bulkdata(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    Path((study_uid, series_uid, sop_uid, path)): Path<(String, String, String, String)>,
) -> Response {
    let Some(path) = TagPath::parse(&path) else {
        return (StatusCode::BAD_REQUEST, "Not a bulk data path: tags and item indexes, e.g. 7FE00010\n").into_response();
    };
    info!(sop_uid = %sop_uid, path = %path, "WADO-RS: bulk data");
    let meter = meter_of(meter);
    meter.scope(Some(&study_uid), Some(&series_uid), Some(&sop_uid));
    let accept = accept_of(&headers);
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let study = study_uid.clone();
    let id = InstanceUids { study_uid, series_uid, sop_uid };
    let (result, relayed) =
        track_relay(meter.backend(state.backend.bulkdata(&id, &path, accept.as_deref(), token.as_deref()))).await;
    audit_bulk(audit, &study, bulk_ok(&result), relayed);
    bulk_response(result, accept.as_deref(), state.backend.is_relay(), &meter)
}

/// Parse a frame list: comma-separated, 1-based.
fn parse_frames(list: &str) -> Option<Vec<u32>> {
    let frames: Vec<u32> = list.split(',').map(|f| f.trim().parse().ok().filter(|&n| n > 0)).collect::<Option<_>>()?;
    (!frames.is_empty()).then_some(frames)
}

/// `GET …/instances/{sop}/frames/{list}`
#[allow(clippy::too_many_arguments)]
pub async fn frames(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    Path((study_uid, series_uid, sop_uid, list)): Path<(String, String, String, String)>,
) -> Response {
    let Some(frames) = parse_frames(&list) else {
        return (StatusCode::BAD_REQUEST, "Frame numbers are a comma-separated list, starting at 1\n").into_response();
    };
    info!(sop_uid = %sop_uid, frames = %list, "WADO-RS: frames");
    let meter = meter_of(meter);
    meter.scope(Some(&study_uid), Some(&series_uid), Some(&sop_uid));
    let accept = accept_of(&headers);
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let study = study_uid.clone();
    let id = InstanceUids { study_uid, series_uid, sop_uid };
    let (result, relayed) =
        track_relay(meter.backend(state.backend.frames(&id, &frames, accept.as_deref(), token.as_deref()))).await;
    audit_bulk(audit, &study, bulk_ok(&result), relayed);
    bulk_response(result, accept.as_deref(), state.backend.is_relay(), &meter)
}

/// `GET {mount}/bulkdata-relay/{*rest}`: a `BulkDataURI` of a DICOMweb
/// backend, rewritten by `/metadata`, fetched from that backend with the
/// request's token. The host is the configured backend's, and `rest` may not
/// climb out of its path, so this is no open proxy.
#[allow(clippy::too_many_arguments)]
pub async fn bulkdata_relay(
    State(state): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(auth): Extension<Option<AuthToken>>,
    identity: Option<Extension<VerifiedIdentity>>,
    meter: Option<Extension<OpMeter>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    // The raw path, not the decoded one: what the backend gave is sent back
    // to it as it was.
    let raw = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or_default();
    let Some(rest) = raw.split_once(crate::backend::BULKDATA_RELAY).map(|(_, r)| r.to_string()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !relay_path_ok(&rest) {
        return (StatusCode::BAD_REQUEST, "Relayed bulk data path may not contain '..', '.' or empty segments\n")
            .into_response();
    }
    let meter = meter_of(meter);
    let accept = accept_of(&headers);
    let token = token_of(&auth);
    let audit = audit_parties(&state, &addr, identity, token.as_deref());
    let result = meter.backend(state.backend.relay_bulkdata(&rest, accept.as_deref(), token.as_deref())).await;
    // The backend's own URI: named by study when it says which; an opaque
    // one leaves nothing to name the record by.
    if let Some(study) = relayed_study(&rest) {
        let ok = result.as_ref().is_ok_and(|resp| resp.status().is_success());
        audit_bulk(audit, study, ok, true);
    }
    match result {
        Ok(resp) => relayed(resp),
        Err(e) => GatewayError::from_backend(e, state.backend.is_relay()).into_response(),
    }
}

/// The study UID of a relayed bulk data path that follows the
/// `studies/{uid}` pattern.
fn relayed_study(rest: &str) -> Option<&str> {
    let path = rest.split('?').next().unwrap_or_default();
    let mut segments = path.split('/');
    segments.find(|s| *s == "studies")?;
    segments.next().filter(|uid| !uid.is_empty())
}

/// `/a/b?q`: no empty, `.` or `..` segment in the path, encoded or not.
fn relay_path_ok(rest: &str) -> bool {
    let path = rest.split('?').next().unwrap_or_default();
    let Some(path) = path.strip_prefix('/') else { return false };
    !path.is_empty()
        && path.split('/').all(|segment| {
            let decoded = segment.to_ascii_lowercase().replace("%2e", ".");
            !segment.is_empty() && decoded != "." && decoded != ".." && !decoded.contains("%2f") && !decoded.contains('\\')
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_checked_before_they_are_reflected() {
        for ok in ["gw", "gw:8080", "10.0.0.1:80", "pacs.example.org", "[::1]:8080", "[fe80::1]"] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in ["", "gw:", "gw:99999", "evil.com/x", "a b", "gw:80:80", "[::1", "[::1]x", "\"x\"", "gw\r\nX: y"] {
            assert!(!valid_host(bad), "{bad:?}");
        }
    }

    #[test]
    fn frame_lists_are_one_based() {
        assert_eq!(parse_frames("1,3, 2"), Some(vec![1, 3, 2]));
        for bad in ["0", "", "1,,2", "x", "-1"] {
            assert_eq!(parse_frames(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn relayed_study_is_read_from_the_path() {
        assert_eq!(relayed_study("/studies/1.2.3/series/4/instances/5/bulk/7fe00010"), Some("1.2.3"));
        assert_eq!(relayed_study("/bulk/abc?studies=1"), None);
        assert_eq!(relayed_study("/studies/"), None);
    }

    #[test]
    fn relayed_paths_cannot_climb_out() {
        assert!(relay_path_ok("/studies/1/series/2/instances/3/bulk/7fe00010"));
        assert!(relay_path_ok("/bulk/abc?x=1&y=2"));
        for bad in ["", "/", "/a/../b", "/a/%2E%2E/b", "//evil", "/a//b", "/./a", "/a/%2fb", "a/b"] {
            assert!(!relay_path_ok(bad), "{bad:?}");
        }
    }
}
