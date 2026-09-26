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
//! Records every inbound request, with the headers that negotiate what the
//! response carries, for the admin UI's Associations tab.
//!
//! Outermost of the router's layers, so a request shed by the concurrency
//! limits is listed with its 503 too.

use std::{
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
};

use axum::{
    body::Body,
    extract::{ConnectInfo, MatchedPath, Request, State},
    http::{header, HeaderMap, Method, Version},
    middleware::Next,
    response::Response,
};
use bytes::Bytes;
use http_body::{Body as _, Frame, SizeHint};

use crate::tui::{
    http_requests::{HttpRequestEnd, NewHttpRequest},
    GatewayState,
};

/// State for [`record_request`].
pub(super) struct RequestLog {
    pub gateway: Arc<GatewayState>,
    /// Normalised FHIR mount, when the FHIR frontend is served.
    pub fhir_mount: Option<String>,
}

/// Request headers worth showing. `Authorization` is kept as its scheme only,
/// cookies not at all.
const REQUEST_HEADERS: &[&str] = &[
    "host",
    "user-agent",
    "accept",
    "accept-charset",
    "accept-encoding",
    "content-type",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "origin",
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-proto",
];

const RESPONSE_HEADERS: &[&str] = &[
    "content-type",
    "content-length",
    "content-encoding",
    "content-location",
    "location",
    "retry-after",
    "warning",
    "www-authenticate",
];

/// Query parameters whose values are shown. Anything else can be a patient's
/// name, ID or birth date; its name is listed, its value not.
const QUERY_VALUES: &[&str] = &[
    // QIDO-RS and WADO-RS
    "limit", "offset", "includefield", "fuzzymatching", "accept", "charset",
    "Modality", "00080060", "ModalitiesInStudy", "00080061",
    "StudyInstanceUID", "0020000D", "SeriesInstanceUID", "0020000E",
    "SOPInstanceUID", "00080018", "SOPClassUID", "00080016",
    // changes feed
    "since", "level",
    // FHIR
    "_include", "_count", "_format", "_summary", "modality", "study",
];

/// Whether a query parameter's value may be shown. Also used for the
/// DICOMweb backend's requests in the Performance tab.
pub(crate) fn query_value_shown(name: &str) -> bool {
    QUERY_VALUES.iter().any(|allowed| allowed.eq_ignore_ascii_case(name))
}

/// Longest header value kept; `Accept` lists and user agents can run long.
const MAX_VALUE: usize = 1024;

pub(super) async fn record_request(
    State(log): State<Arc<RequestLog>>,
    request: Request,
    next: Next,
) -> Response {
    let route = request.extensions().get::<MatchedPath>().map(MatchedPath::as_str);
    let entry = NewHttpRequest {
        method: request.method().to_string(),
        version: version_label(request.version()),
        path: request.uri().path().to_string(),
        query: request.uri().query().map(query_params).unwrap_or_default(),
        kind: kind_label(request.method(), route, log.fhir_mount.as_deref()),
        peer_addr: request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.to_string())
            .unwrap_or_default(),
        authorization: request
            .headers()
            .get(header::AUTHORIZATION)
            .map(|v| auth_scheme(v.as_bytes())),
        request_headers: allowed_headers(request.headers(), REQUEST_HEADERS),
    };
    let requests = &log.gateway.http_requests;
    let (id, bytes) = requests.start(entry);
    // Dropped with the handler if the client leaves before the response.
    let guard = RequestGuard { gateway: Arc::clone(&log.gateway), id, done: false };

    let response = next.run(request).await;
    requests.responded(id, response.status().as_u16(), allowed_headers(response.headers(), RESPONSE_HEADERS));
    response.map(|inner| Body::new(RecordedBody { inner, bytes, guard }))
}

/// What the Associations tab lists the request as.
fn kind_label(method: &Method, route: Option<&str>, fhir_mount: Option<&str>) -> &'static str {
    let Some(route) = route else {
        return "Unrouted";
    };
    if let Some(kind) = super::perf::classify(method, route, fhir_mount) {
        return kind.label();
    }
    // The request column shows the method, so OPTIONS needs no label of its own.
    if *method == Method::OPTIONS || route.ends_with("/capabilities") {
        "Capabilities"
    } else if route.contains("/send-requests/") {
        if *method == Method::POST { "SEND-RS" } else { "SEND-RS status" }
    } else if route.ends_with("/health") {
        "Health check"
    } else {
        "Other"
    }
}

fn version_label(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2",
        Version::HTTP_3 => "HTTP/3",
        _ => "HTTP",
    }
}

/// The scheme alone: whatever follows it is the credential.
fn auth_scheme(value: &[u8]) -> String {
    let scheme = value.split(|b| b.is_ascii_whitespace()).next().unwrap_or_default();
    if !scheme.is_empty() && scheme.len() <= 32 && scheme.iter().all(u8::is_ascii_alphanumeric) {
        String::from_utf8_lossy(scheme).into_owned()
    } else {
        "(unrecognised)".to_string()
    }
}

fn allowed_headers(headers: &HeaderMap, allowed: &[&'static str]) -> Vec<(&'static str, String)> {
    allowed
        .iter()
        .filter_map(|&name| {
            let values: Vec<_> = headers
                .get_all(name)
                .iter()
                .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
                .collect();
            (!values.is_empty()).then(|| (name, truncate(values.join(", "))))
        })
        .collect()
}

fn query_params(query: &str) -> Vec<(String, Option<String>)> {
    form_urlencoded::parse(query.as_bytes())
        .map(|(name, value)| {
            let shown = query_value_shown(&name);
            let value = shown.then(|| truncate(value.into_owned()));
            (truncate(name.into_owned()), value)
        })
        .collect()
}

fn truncate(mut s: String) -> String {
    if s.len() > MAX_VALUE {
        let mut end = MAX_VALUE;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
        s.push('…');
    }
    s
}

/// Ends the request's record exactly once: normally from the body, as
/// aborted when dropped before that.
struct RequestGuard {
    gateway: Arc<GatewayState>,
    id: u64,
    done: bool,
}

impl RequestGuard {
    fn finish(&mut self, end: HttpRequestEnd) {
        if !std::mem::replace(&mut self.done, true) {
            self.gateway.http_requests.finish(self.id, end);
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.finish(HttpRequestEnd::Aborted);
    }
}

/// Response body that counts what it hands over and ends the record with it.
struct RecordedBody {
    inner: Body,
    bytes: Arc<AtomicU64>,
    guard: RequestGuard,
}

impl http_body::Body for RecordedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                }
            }
            Poll::Ready(Some(Err(_))) => this.guard.finish(HttpRequestEnd::Failed),
            Poll::Ready(None) => this.guard.finish(HttpRequestEnd::Complete),
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for RecordedBody {
    fn drop(&mut self) {
        // As in `MeteredBody`: a body that reports its end is not polled again,
        // so being dropped there is a normal finish.
        if self.inner.is_end_stream() {
            self.guard.finish(HttpRequestEnd::Complete);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_authorization_scheme_is_kept() {
        assert_eq!(auth_scheme(b"Bearer eyJhbGciOi.secret.sig"), "Bearer");
        assert_eq!(auth_scheme(b"Basic dXNlcjpwYXNz"), "Basic");
        assert_eq!(auth_scheme(b"eyJhbGciOi.secret"), "(unrecognised)");
        assert_eq!(auth_scheme(b""), "(unrecognised)");
    }

    #[test]
    fn query_values_are_shown_only_where_allowed() {
        let params = query_params("PatientName=DOE%5EJOHN&limit=10&StudyInstanceUID=1.2.3&00100020=X");
        assert_eq!(
            params,
            vec![
                ("PatientName".to_string(), None),
                ("limit".to_string(), Some("10".to_string())),
                ("StudyInstanceUID".to_string(), Some("1.2.3".to_string())),
                ("00100020".to_string(), None),
            ]
        );
    }

    #[test]
    fn only_allowed_headers_are_kept() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, "application/dicom; transfer-syntax=*".parse().unwrap());
        headers.insert(header::COOKIE, "session=secret".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        let kept = allowed_headers(&headers, REQUEST_HEADERS);
        assert_eq!(kept, vec![("accept", "application/dicom; transfer-syntax=*".to_string())]);
    }

    #[tokio::test]
    async fn requests_are_logged_with_their_negotiation() {
        use std::{sync::Mutex, time::{Duration, Instant}};

        use crate::{
            app_state::AppState,
            backend::{Backend, InstanceData},
            dicomweb::server::build_router,
            tui::{
                http_requests::HttpRequestEnd,
                state::{GatewayConfig, GatewayState},
            },
        };

        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![InstanceData {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.4.5".to_string(),
                transfer_syntax: "1.2.840.10008.1.2".to_string(),
                payload: b"dataset".to_vec().into(),
            }])),
            store_calls: Arc::new(Mutex::new(Vec::new())),
            retrieve_stream: Arc::new(Mutex::new(None)),
            retrieve_options: Default::default(),
            inventory: None,
        };
        let gateway = GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: None,
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
        });
        let router = build_router(
            Arc::new(AppState::new(backend, Arc::clone(&gateway), None, 3600)),
            "/dicomweb",
            None,
            None,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });

        let client = reqwest::Client::new();
        let wado = client
            .get(format!("{base}/dicomweb/studies/1.2.3/series/1.2.3.4/instances/1.2.3.4.5?PatientName=DOE"))
            .header(header::ACCEPT, "multipart/related; type=\"application/dicom\"; transfer-syntax=*")
            .header(header::AUTHORIZATION, "Bearer secret-token")
            .header(header::USER_AGENT, "test-viewer/1.0")
            .send()
            .await
            .unwrap();
        assert_eq!(wado.status().as_u16(), 200);
        wado.bytes().await.unwrap();
        let missing = client.get(format!("{base}/nowhere")).send().await.unwrap();
        assert_eq!(missing.status().as_u16(), 404);
        missing.bytes().await.unwrap();

        // Ended as the body finishes, a moment after the client has it.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let finished = {
                let entries = gateway.http_requests.lock_pruned(Instant::now());
                entries.len() == 2 && entries.iter().all(|r| r.ended.is_some())
            };
            if finished {
                break;
            }
            assert!(Instant::now() < deadline, "requests never finished");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.abort();

        let entries = gateway.http_requests.lock_pruned(Instant::now());
        let wado = &entries[0];
        assert_eq!(wado.request.kind, "WADO-RS instance");
        assert_eq!((wado.status, wado.ended.map(|(_, e)| e)), (Some(200), Some(HttpRequestEnd::Complete)));
        assert!(wado.bytes() > 0);
        assert_eq!(wado.request.authorization.as_deref(), Some("Bearer"));
        assert_eq!(wado.request.query, vec![("PatientName".to_string(), None)]);
        let header = |name| wado.request.request_headers.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str());
        assert_eq!(header("user-agent"), Some("test-viewer/1.0"));
        assert!(header("accept").is_some_and(|v| v.contains("transfer-syntax=*")));
        assert!(
            !format!("{wado:?}").contains("secret-token"),
            "the credential is kept nowhere in the record"
        );
        assert!(wado.response_headers.iter().any(|(n, v)| *n == "content-type" && v.contains("multipart/related")));

        let missing = &entries[1];
        assert_eq!((missing.request.kind, missing.status), ("Unrouted", Some(404)));
    }

    #[test]
    fn requests_are_labelled_by_route() {
        let label = |method: Method, route: Option<&str>| kind_label(&method, route, Some("/fhir"));
        assert_eq!(label(Method::GET, Some("/dicomweb/studies")), "QIDO-RS studies");
        assert_eq!(label(Method::OPTIONS, Some("/dicomweb/studies")), "Capabilities");
        assert_eq!(label(Method::POST, Some("/dicomweb/studies/send-requests/{tx_uid}")), "SEND-RS");
        assert_eq!(label(Method::GET, Some("/dicomweb/health")), "Health check");
        assert_eq!(label(Method::GET, None), "Unrouted");
    }
}
