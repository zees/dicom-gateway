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
//! Performance measurement for DICOMWeb and FHIR requests.
//!
//! An operation closes when its last body byte has been handed to the
//! connection, not when the handler returns: a WADO-RS response streams for as
//! long as the retrieve runs. See plan 20.

use std::{
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Instant,
};

use axum::{
    body::Body,
    extract::{ConnectInfo, Extension, MatchedPath, Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};
use bytes::Bytes;
use http_body::{Body as _, Frame, SizeHint};

use crate::perf::{OpDone, OpKind, OpMeter, Outcome, PerfRecorder};

/// State for [`measure_request`].
pub struct HttpPerf {
    pub recorder: Arc<PerfRecorder>,
    /// Backend label of this router's `AppState`.
    pub via: &'static str,
    /// Normalised FHIR mount, when the FHIR frontend is served.
    pub fhir_mount: Option<String>,
}

/// The request's meter, or a detached one where the router carries no
/// measuring layer.
pub fn meter_of(ext: Option<Extension<OpMeter>>) -> OpMeter {
    ext.map(|Extension(meter)| meter).unwrap_or_else(OpMeter::start)
}

/// Which measured operation a request is, from its matched route and method.
/// `None` for everything that is not recorded.
pub(super) fn classify(method: &Method, route: &str, fhir_mount: Option<&str>) -> Option<OpKind> {
    if let Some(mount) = fhir_mount
        && route.strip_prefix(mount).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    {
        return Some(OpKind::Fhir);
    }
    // SEND-RS is measured as its background transaction, its status polls not at all.
    if route.contains("/send-requests/") {
        return None;
    }

    let retrieve_or_delete = |retrieve| match *method {
        Method::GET => Some(retrieve),
        Method::DELETE => Some(OpKind::Delete),
        _ => None,
    };
    let get = *method == Method::GET;

    if route.ends_with("/metadata") {
        get.then_some(OpKind::WadoMetadata)
    } else if route.contains("/bulkdata/") || route.contains("/bulkdata-relay/") {
        get.then_some(OpKind::WadoBulkdata)
    } else if route.contains("/frames/") {
        get.then_some(OpKind::WadoFrames)
    } else if route.ends_with("/instances/{sop_uid}") {
        retrieve_or_delete(OpKind::WadoInstance)
    } else if route.ends_with("/series/{series_uid}") {
        retrieve_or_delete(OpKind::WadoSeries)
    } else if route.ends_with("/studies/{study_uid}") {
        retrieve_or_delete(OpKind::WadoStudy)
    } else if route.ends_with("/instances") {
        get.then_some(OpKind::QidoInstances)
    } else if route.ends_with("/series") {
        get.then_some(OpKind::QidoSeries)
    } else if route.ends_with("/studies") {
        match *method {
            Method::GET => Some(OpKind::QidoStudies),
            Method::POST => Some(OpKind::Stow),
            _ => None,
        }
    } else if route.ends_with("/changes") {
        get.then_some(OpKind::Changes)
    } else {
        None
    }
}

/// Start the operation's clock, hand the handler its meter, and wrap the
/// response body so the operation is recorded when the body has gone.
pub(super) async fn measure_request(
    State(perf): State<Arc<HttpPerf>>,
    mut request: Request,
    next: Next,
) -> Response {
    let meter = OpMeter::start();
    let kind = request
        .extensions()
        .get::<MatchedPath>()
        .and_then(|route| classify(request.method(), route.as_str(), perf.fhir_mount.as_deref()));
    // A kind switched off costs nothing: no meter, no wrapped body.
    let Some(kind) = kind.filter(|kind| perf.recorder.is_recorded(*kind)) else {
        return next.run(request).await;
    };
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.to_string())
        .unwrap_or_default();

    request.extensions_mut().insert(meter.clone());
    let response = next.run(request).await;
    // Headers are ready: for HTTP that is the first result.
    meter.first();

    let status = response.status().as_u16();
    let done = OpDone {
        kind,
        outcome: Outcome::from_http_status(status, kind),
        status: Some(status),
        via: perf.via,
        peer,
        assoc_id: None,
    };
    let recorder = Arc::clone(&perf.recorder);
    response.map(|inner| {
        Body::new(MeteredBody { inner, meter, recorder, done: Some(done), yielded: None })
    })
}

/// Response body that closes its operation once the last frame has gone.
struct MeteredBody {
    inner: Body,
    meter: OpMeter,
    recorder: Arc<PerfRecorder>,
    /// Taken when the operation is recorded, so it is recorded exactly once.
    done: Option<OpDone>,
    /// When the previous frame was handed over. The connection asks for the
    /// next one once it has written that, so the gap is delivery time.
    yielded: Option<Instant>,
}

impl MeteredBody {
    fn finish(&mut self, outcome: Option<Outcome>) {
        if let Some(t) = self.yielded.take() {
            self.meter.add_delivery(t.elapsed());
        }
        if let Some(mut done) = self.done.take() {
            if let Some(outcome) = outcome {
                done.outcome = outcome;
            }
            self.recorder.record_op(&self.meter, done);
        }
    }
}

impl http_body::Body for MeteredBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        if let Some(t) = this.yielded.take() {
            this.meter.add_delivery(t.elapsed());
        }
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.meter.bytes(data.len() as u64);
                }
                this.yielded = Some(Instant::now());
            }
            Poll::Ready(Some(Err(_))) => this.finish(Some(Outcome::Failure)),
            Poll::Ready(None) => this.finish(None),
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

impl Drop for MeteredBody {
    fn drop(&mut self) {
        // A body that reports its end is not polled again, so being dropped at
        // the end is a normal finish. Dropped anywhere else, the client left.
        let outcome = (!self.inner.is_end_stream()).then_some(Outcome::Aborted);
        self.finish(outcome);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use dicom_object::InMemDicomObject;

    use super::*;
    use crate::{
        app_state::AppState,
        backend::{Backend, InstanceData},
        dicomweb::server::build_router,
        tui::state::{GatewayConfig, GatewayState},
    };

    #[test]
    fn routes_classify_by_pattern_and_method() {
        let c = |method: Method, route: &str| classify(&method, route, Some("/fhir"));

        assert_eq!(c(Method::GET, "/dicomweb/studies"), Some(OpKind::QidoStudies));
        assert_eq!(c(Method::POST, "/dicomweb/studies"), Some(OpKind::Stow));
        assert_eq!(c(Method::GET, "/dicomweb/studies/{study_uid}/series"), Some(OpKind::QidoSeries));
        assert_eq!(
            c(Method::GET, "/dicomweb/studies/{study_uid}/series/{series_uid}/instances"),
            Some(OpKind::QidoInstances),
        );
        assert_eq!(c(Method::GET, "/dicomweb/studies/{study_uid}"), Some(OpKind::WadoStudy));
        assert_eq!(
            c(Method::GET, "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}"),
            Some(OpKind::WadoInstance),
        );
        assert_eq!(
            c(Method::DELETE, "/dicomweb/studies/{study_uid}/series/{series_uid}"),
            Some(OpKind::Delete),
        );
        assert_eq!(c(Method::GET, "/dicomweb/changes"), Some(OpKind::Changes));
        assert_eq!(c(Method::GET, "/dicomweb/studies/{study_uid}/metadata"), Some(OpKind::WadoMetadata));
        assert_eq!(
            c(Method::GET, "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/metadata"),
            Some(OpKind::WadoMetadata),
        );
        assert_eq!(
            c(Method::GET, "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/bulkdata/{*path}"),
            Some(OpKind::WadoBulkdata),
        );
        assert_eq!(c(Method::GET, "/dicomweb/bulkdata-relay/{*rest}"), Some(OpKind::WadoBulkdata));
        assert_eq!(
            c(Method::GET, "/dicomweb/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/{frames}"),
            Some(OpKind::WadoFrames),
        );
        assert_eq!(c(Method::GET, "/fhir/Patient/{id}"), Some(OpKind::Fhir));

        assert_eq!(c(Method::OPTIONS, "/dicomweb/studies"), None);
        assert_eq!(c(Method::OPTIONS, "/dicomweb/studies/{study_uid}"), None);
        assert_eq!(c(Method::POST, "/dicomweb/studies/send-requests/{tx_uid}"), None);
        assert_eq!(c(Method::GET, "/dicomweb/studies/{study_uid}/series/send-requests/{tx_uid}"), None);
        assert_eq!(c(Method::GET, "/dicomweb/health"), None);
        assert_eq!(c(Method::GET, "/dicomweb/capabilities"), None);
        assert_eq!(c(Method::GET, "/fhirish/studies"), Some(OpKind::QidoStudies), "a prefix is not a mount");
    }

    #[tokio::test]
    async fn requests_are_recorded_when_their_body_completes() {
        let backend = Backend::Test {
            echo_ok: true,
            find_result: Arc::new(Mutex::new(vec![
                InMemDicomObject::new_empty(),
                InMemDicomObject::new_empty(),
            ])),
            find_fail: false,
            retrieve_result: Arc::new(Mutex::new(vec![InstanceData {
                sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".to_string(),
                sop_instance_uid: "1.2.3.4.100".to_string(),
                transfer_syntax: "1.2.840.10008.1.2".to_string(),
                payload: Default::default(),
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
        let recorder = Arc::clone(&gateway.perf);
        let router = build_router(Arc::new(AppState::new(backend, gateway, None, 3600)), "/dicomweb", None, None);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });

        let client = reqwest::Client::new();
        let qido = client.get(format!("{base}/dicomweb/studies")).send().await.unwrap();
        assert_eq!(qido.status().as_u16(), 200);
        qido.bytes().await.unwrap();
        let wado = client.get(format!("{base}/dicomweb/studies/1.2.3")).send().await.unwrap();
        assert_eq!(wado.status().as_u16(), 200);
        wado.bytes().await.unwrap();
        client.get(format!("{base}/dicomweb/health")).send().await.unwrap();

        // Recorded as the body finishes, a moment after the client has it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let report = loop {
            let report = recorder.report(0, 0, 0);
            if report.ops.len() >= 2 {
                break report;
            }
            assert!(Instant::now() < deadline, "operations were never recorded");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        server.abort();

        assert_eq!(report.ops.len(), 2, "health checks are not measured");
        let qido = &report.ops[0];
        assert_eq!((qido.kind.as_str(), qido.outcome.as_str()), ("qido_studies", "success"));
        assert_eq!((qido.status, qido.instances, qido.via.as_str()), (Some(200), 2, "test"));
        assert!(qido.bytes > 0, "response body bytes are counted");
        let wado = &report.ops[1];
        assert_eq!((wado.kind.as_str(), wado.instances), ("wado_study", 1));
        assert!(wado.first_us.is_some());
        assert_eq!(wado.study_uid.as_deref(), Some("1.2.3"));
        assert_eq!(wado.sop_instance_uid.as_deref(), Some("1.2.3.4.100"));
        assert_eq!(
            (wado.sop_classes[0].name.as_str(), wado.sop_classes[0].count),
            ("CT Image Storage", 1)
        );
    }
}
