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
//! Retrying a DICOMweb GET the server asked to be sent again later, and a
//! STOW-RS POST that was refused as busy or got no answer.
//!
//! Behind a DIMSE frontend nothing else can: the SCU sees a failed C-GET
//! sub-operation, not an HTTP status it could back off on, so an image the
//! server shed under load is simply missing.

use std::time::Duration;

use reqwest::{header::{HeaderMap, RETRY_AFTER}, RequestBuilder, Response, StatusCode};
use tracing::{debug, info, warn};

use crate::perf::BackendRequest;

/// Retries after the first attempt. Against a server asking for one second —
/// as this gateway's own frontend does when it sheds — a request gives up
/// after about three seconds.
const MAX_RETRIES: usize = 3;

/// Longest pause taken, whatever `Retry-After` asks for. The request is one
/// image a DIMSE client is waiting on; a server that wants minutes is better
/// reported as failing.
const MAX_PAUSE: Duration = Duration::from_secs(2);

/// Pauses by retry number when the server sends no usable `Retry-After`.
const FALLBACK_PAUSES_MS: [u64; MAX_RETRIES] = [100, 500, 1000];

/// Send a GET, sending it again while the server answers
/// `503 Service Unavailable` or `429 Too Many Requests`.
///
/// Only those two are retried: they are the server saying the request was not
/// handled and may be repeated. Other errors, including a failed connection,
/// return at once. Once the retries run out the last busy response is returned
/// for the caller to report like any other status.
///
/// `request` times each attempt and each pause for the Performance tab.
pub(super) async fn send_retrying(req: RequestBuilder, request: &mut BackendRequest) -> reqwest::Result<Response> {
    // A GET has no body, so it always clones; anything else is sent once.
    if req.try_clone().is_none() {
        return send_once(req, request).await;
    }
    let mut retries = 0;
    loop {
        let Some(attempt) = req.try_clone() else { unreachable!("cloned above") };
        let resp = send_once(attempt, request).await?;
        match retry_pause(resp.status(), resp.headers(), retries) {
            None => {
                if retries > 0 {
                    info!(retries, status = %resp.status(), url = %resp.url(), "DICOMweb request answered after retrying");
                }
                return Ok(resp);
            }
            Some(_) if retries == MAX_RETRIES => {
                warn!(retries, status = %resp.status(), url = %resp.url(), "DICOMweb server still busy, giving up");
                return Ok(resp);
            }
            Some(pause) => {
                retries += 1;
                debug!(retry = retries, pause_ms = pause.as_millis() as u64, status = %resp.status(),
                       url = %resp.url(), "DICOMweb server busy, retrying");
                drop(resp);
                request.retry_pause(tokio::time::sleep(pause)).await;
            }
        }
    }
}

/// Send a STOW-RS POST, building it afresh with `make` for every attempt —
/// its body is a stream, which cannot be cloned.
///
/// Besides the busy answers [`send_retrying`] retries, a POST is also sent
/// again when it got no answer at all but did not time out: a refused or
/// reset connection, most often a pooled keep-alive connection the server had
/// already closed. Re-sending a store is safe; a server that did take the
/// first copy sees the second as a duplicate of the same SOP Instance UID.
/// A timeout is not retried — the DIMSE client waiting on its C-STORE-RSP
/// has waited long enough by then.
///
/// `gate` is passed through once per attempt, never held across a pause.
pub(super) async fn post_retrying(
    mut make: impl FnMut(&mut BackendRequest) -> RequestBuilder,
    gate: &super::stow::StoreGate,
    payload_len: u64,
    request: &mut BackendRequest,
) -> reqwest::Result<Response> {
    let mut retries = 0;
    loop {
        let pass = request.pool_wait(gate.admit(payload_len)).await;
        let req = make(request);
        let sent = request.uploading(req.send()).await;
        drop(pass);
        let pause = match &sent {
            Ok(resp) => {
                request.responded(resp.status().as_u16());
                retry_pause(resp.status(), resp.headers(), retries)
            }
            Err(e) if is_unanswered(e) => Some(Duration::from_millis(FALLBACK_PAUSES_MS[retries.min(MAX_RETRIES - 1)])),
            Err(_) => None,
        };
        match (sent, pause) {
            (Err(e), Some(_)) if retries == MAX_RETRIES => {
                warn!(retries, error = %e, "STOW-RS still unanswered, giving up");
                request.failed(super::describe(&e));
                return Err(e);
            }
            (Err(e), None) => {
                request.failed(super::describe(&e));
                return Err(e);
            }
            (Ok(resp), None) => {
                if retries > 0 {
                    info!(retries, status = %resp.status(), url = %resp.url(), "STOW-RS answered after retrying");
                }
                return Ok(resp);
            }
            (Ok(resp), Some(_)) if retries == MAX_RETRIES => {
                warn!(retries, status = %resp.status(), url = %resp.url(), "DICOMweb server still busy, giving up");
                return Ok(resp);
            }
            (sent, Some(pause)) => {
                retries += 1;
                match &sent {
                    Ok(resp) => debug!(retry = retries, pause_ms = pause.as_millis() as u64, status = %resp.status(),
                                       "STOW-RS server busy, retrying"),
                    Err(e) => debug!(retry = retries, pause_ms = pause.as_millis() as u64, error = %super::describe(e),
                                     "STOW-RS got no answer, retrying"),
                }
                drop(sent);
                request.retry_pause(tokio::time::sleep(pause)).await;
            }
        }
    }
}

/// A request that got no answer, quickly: worth sending again. A timeout is
/// excluded — it already took the full read timeout.
fn is_unanswered(e: &reqwest::Error) -> bool {
    !e.is_timeout() && (e.is_connect() || e.is_request())
}

/// One attempt, timed on `request`.
async fn send_once(req: RequestBuilder, request: &mut BackendRequest) -> reqwest::Result<Response> {
    match request.attempt(req.send()).await {
        Ok(resp) => {
            request.responded(resp.status().as_u16());
            Ok(resp)
        }
        Err(e) => {
            request.failed(super::describe(&e));
            Err(e)
        }
    }
}

/// How long to wait before retry number `retry` (0-based), or `None` when the
/// response is not one to retry.
fn retry_pause(status: StatusCode, headers: &HeaderMap, retry: usize) -> Option<Duration> {
    if status != StatusCode::SERVICE_UNAVAILABLE && status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }
    // Only the delay-seconds form; an HTTP-date falls back to the schedule.
    let asked = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs);
    let fallback = Duration::from_millis(FALLBACK_PAUSES_MS[retry.min(MAX_RETRIES - 1)]);
    Some(asked.unwrap_or(fallback).min(MAX_PAUSE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn retry_after(value: Option<&'static str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(v) = value {
            headers.insert(RETRY_AFTER, HeaderValue::from_static(v));
        }
        headers
    }

    #[test]
    fn only_busy_answers_are_retried() {
        for status in [StatusCode::OK, StatusCode::NOT_FOUND, StatusCode::INTERNAL_SERVER_ERROR, StatusCode::BAD_GATEWAY] {
            assert_eq!(retry_pause(status, &retry_after(Some("1")), 0), None, "{status}");
        }
        assert!(retry_pause(StatusCode::SERVICE_UNAVAILABLE, &retry_after(None), 0).is_some());
        assert!(retry_pause(StatusCode::TOO_MANY_REQUESTS, &retry_after(None), 0).is_some());
    }

    #[test]
    fn retry_after_is_honoured_up_to_the_cap() {
        let busy = StatusCode::SERVICE_UNAVAILABLE;
        assert_eq!(retry_pause(busy, &retry_after(Some("1")), 0), Some(Duration::from_secs(1)));
        assert_eq!(retry_pause(busy, &retry_after(Some("600")), 0), Some(MAX_PAUSE));
    }

    #[test]
    fn without_a_usable_retry_after_the_schedule_applies() {
        let busy = StatusCode::TOO_MANY_REQUESTS;
        assert_eq!(retry_pause(busy, &retry_after(None), 0), Some(Duration::from_millis(100)));
        assert_eq!(retry_pause(busy, &retry_after(None), 2), Some(Duration::from_millis(1000)));
        assert_eq!(
            retry_pause(busy, &retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")), 1),
            Some(Duration::from_millis(500)),
        );
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn retries_until_the_server_has_room() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503).insert_header("Retry-After", "0"))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .with_priority(2)
            .mount(&server)
            .await;

        let resp = send_retrying(reqwest::Client::new().get(server.uri()), &mut BackendRequest::default()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(requests(&server).await, 3);
    }

    #[tokio::test]
    async fn gives_up_with_the_last_busy_answer() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .mount(&server)
            .await;

        let resp = send_retrying(reqwest::Client::new().get(server.uri()), &mut BackendRequest::default()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(requests(&server).await, 1 + MAX_RETRIES);
    }

    #[tokio::test]
    async fn other_errors_are_sent_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let resp = send_retrying(reqwest::Client::new().get(server.uri()), &mut BackendRequest::default()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(requests(&server).await, 1);
    }
}
