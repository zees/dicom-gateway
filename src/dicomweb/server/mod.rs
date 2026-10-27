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
//! DICOMWeb server (HTTP frontend): axum router and run loop.

pub mod auth;
pub mod changes;
pub mod delete;
pub mod http;
pub mod perf;
pub mod qido;
pub(crate) mod request_log;
pub mod send;
pub mod stow;
pub mod wado;

use std::{net::SocketAddr, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use anyhow::{Context, Result};
use axum::{
    extract::{ConnectInfo, Extension, State},
    http::{header, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::{delete, get, options, post, MethodRouter},
    Router,
};
use axum::serve::ListenerExt;
use axum_server::{
    accept::NoDelayAcceptor,
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use tokio::sync::{watch, Semaphore};
use tower_http::trace::TraceLayer;
use tracing::{debug, info, warn};

use crate::{
    app_state::AppState,
    config::{DicomWebFrontendConfig, DicomWebService, FrontendConfig},
    frontend_tls::{self, FrontendListener, ServerTls},
    limits::PeerLimiter,
};

/// In-flight request caps for the DICOMWeb frontend.
///
/// Unlike the DIMSE listener, the HTTP frontend has no natural admission point:
/// axum accepts everything the OS hands it. Without a cap, N concurrent clients
/// pile arbitrarily many requests onto a backend connection pool an order of
/// magnitude smaller, so the queue — not the client — absorbs the overload.
/// Requests over the cap are shed with 503 so callers back off instead.
pub struct RequestLimits {
    global: Arc<Semaphore>,
    per_client: Option<Arc<PeerLimiter>>,
}

impl RequestLimits {
    /// `None` when the frontend config disables the global cap.
    pub fn from_config(cfg: &DicomWebFrontendConfig) -> Option<Arc<Self>> {
        let global = cfg.request_limit()?;
        Some(Arc::new(Self {
            global: Arc::new(Semaphore::new(global)),
            per_client: cfg.per_client_cap().map(PeerLimiter::new),
        }))
    }
}

/// 503 with `Retry-After`, so a client that floods the frontend backs off
/// rather than deepening a queue it cannot see.
fn overloaded(reason: &'static str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(header::RETRY_AFTER, "1")],
        reason,
    )
        .into_response()
}

/// Sheds load above the configured caps before any routing or auth work.
async fn limit_concurrency(
    State(limits): State<Arc<RequestLimits>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    // Non-blocking: queueing here would just relocate the overload.
    let Ok(_permit) = Arc::clone(&limits.global).try_acquire_owned() else {
        warn!(uri = %request.uri(), "DICOMWeb request rejected: global concurrency limit reached");
        return overloaded("Gateway busy: too many concurrent requests
");
    };

    // ConnectInfo is present because the service is built with
    // `into_make_service_with_connect_info`; without it the per-client cap
    // cannot be applied and only the global cap governs.
    let _client_slot = match (&limits.per_client, request.extensions().get::<ConnectInfo<SocketAddr>>()) {
        (Some(per_client), Some(ConnectInfo(addr))) => match per_client.try_admit(addr.ip()) {
            Some(slot) => Some(slot),
            None => {
                warn!(
                    client = %addr.ip(),
                    cap_now = per_client.current_cap_for(addr.ip()),
                    uri = %request.uri(),
                    "DICOMWeb request rejected: per-client concurrency limit reached"
                );
                return overloaded("Gateway busy: too many concurrent requests from this client
");
            }
        },
        _ => None,
    };

    next.run(request).await
}

#[derive(Clone)]
struct InFlightHttpRequest {
    inner: Arc<InFlightHttpRequestInner>,
}

struct InFlightHttpRequestInner {
    gateway: Arc<crate::tui::GatewayState>,
    finished: AtomicBool,
}

impl Drop for InFlightHttpRequest {
    fn drop(&mut self) {
        if !self.inner.finished.swap(true, Ordering::AcqRel) {
            self.inner.gateway.dec_http();
        }
    }
}

async fn track_http_request(
    State(state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    state.gateway.inc_http();
    let mut response = next.run(request).await;
    response.extensions_mut().insert(InFlightHttpRequest {
        inner: Arc::new(InFlightHttpRequestInner {
            gateway: Arc::clone(&state.gateway),
            finished: AtomicBool::new(false),
        }),
    });
    response
}

pub(crate) fn normalize_mount_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/dicomweb".to_string();
    }

    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };

    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    normalized
}

pub fn build_router(
    state: Arc<AppState>,
    mount_path: &str,
    fhir_path: Option<&str>,
    limits: Option<Arc<RequestLimits>>,
) -> Router {
    let mount_path = normalize_mount_path(mount_path);

    let on = |service| state.service_enabled(service);
    let (qido, wado, stow, send) = (
        on(DicomWebService::Qido),
        on(DicomWebService::Wado),
        on(DicomWebService::Stow),
        on(DicomWebService::SendRs),
    );
    // Metadata, bulk data and frames are the JSON side of WADO-RS.
    let wado_json = wado && state.encoding.json();

    let dicomweb_routes = Router::new()
        // ── Capabilities (PS3.18 §8.9) ───────────────────────────────────────
        .route("/", options(http::handlers::options_service_root));
    // ── QIDO-RS (PS3.18 §6.7) / STOW-RS (PS3.18 §6.6) ──────────────────────
    let dicomweb_routes = add_route(dicomweb_routes, "/studies",
        [(qido, get(qido::handlers::search_studies)), (stow, post(stow::handlers::store_instances))],
        options(http::handlers::options_studies));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series",
        [(qido, get(qido::handlers::search_series))],
        options(http::handlers::options_series));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series/{series_uid}/instances",
        [(qido, get(qido::handlers::search_instances))],
        options(http::handlers::options_instances));
    // ── WADO-RS (PS3.18 §6.5) + non-standard DELETE (archive only) ──────────
    // DELETE stays registered either way: `allow_delete` answers it with 405.
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}",
        [(wado, get(wado::handlers::retrieve_study)), (true, delete(delete::handlers::delete_study))],
        options(http::handlers::options_study));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series/{series_uid}",
        [(wado, get(wado::handlers::retrieve_series)), (true, delete(delete::handlers::delete_series))],
        options(http::handlers::options_series_uid));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}",
        [(wado, get(wado::handlers::retrieve_instance)), (true, delete(delete::handlers::delete_instance))],
        options(http::handlers::options_instance_uid));
    // ── WADO-RS metadata, bulk data, frames (PS3.18 §10.4) ───────────────────
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/metadata",
        [(wado_json, get(wado::bulk::metadata_study))],
        options(http::handlers::options_wado_get));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series/{series_uid}/metadata",
        [(wado_json, get(wado::bulk::metadata_series))],
        options(http::handlers::options_wado_get));
    let dicomweb_routes = add_route(dicomweb_routes,
        "/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/metadata",
        [(wado_json, get(wado::bulk::metadata_instance))],
        options(http::handlers::options_wado_get));
    let dicomweb_routes = add_route(dicomweb_routes,
        "/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/bulkdata/{*path}",
        [(wado_json, get(wado::bulk::bulkdata))],
        options(http::handlers::options_wado_get));
    let dicomweb_routes = add_route(dicomweb_routes,
        "/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/frames/{frames}",
        [(wado_json, get(wado::bulk::frames))],
        options(http::handlers::options_wado_get));
    // BulkDataURIs of a DICOMweb backend, rewritten to come through here.
    let dicomweb_routes = add_route(dicomweb_routes, "/bulkdata-relay/{*rest}",
        [(wado_json, get(wado::bulk::bulkdata_relay))],
        options(http::handlers::options_wado_get));
    // ── SEND-RS (Supplement 248) ────────────────────────────────────────────
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/send-requests/{tx_uid}",
        [(send, post(send::handlers::send_studies).get(send::handlers::check_send_studies))],
        options(http::handlers::options_send_requests));
    let dicomweb_routes = add_route(dicomweb_routes, "/studies/{study_uid}/series/send-requests/{tx_uid}",
        [(send, post(send::handlers::send_series_in_study).get(send::handlers::check_send_series_in_study))],
        options(http::handlers::options_send_requests));
    let dicomweb_routes = add_route(dicomweb_routes,
        "/studies/{study_uid}/series/{series_uid}/instances/send-requests/{tx_uid}",
        [(send, post(send::handlers::send_instances_in_series).get(send::handlers::check_send_instances_in_series))],
        options(http::handlers::options_send_requests));

    let dicomweb_routes = dicomweb_routes
        // ── Capabilities alias (convenience, not PS3.18 conformance) ─────────
        .route("/capabilities", get(http::handlers::get_capabilities))
        // ── Health ────────────────────────────────────────────────────────────
        .route("/health", get(http::handlers::get_health));

    // Non-standard change feed, registered only where it can actually answer:
    // any other backend proxies to a remote node whose changes the gateway does
    // not observe. Same predicate that puts `changes` in the capabilities
    // document, so a client is never told about a route that is not there.
    let dicomweb_routes = if state.changes_enabled {
        dicomweb_routes.route("/changes", get(changes::handlers::get_changes))
    } else {
        dicomweb_routes
    };

    let dicomweb_routes = dicomweb_routes
        .layer(middleware::from_fn_with_state(Arc::clone(&state), auth::require_auth))
        .layer(Extension(wado::bulk::MountPath(mount_path.clone())));
    // Outside the auth layer: a browser's preflight carries no credential.
    let dicomweb_routes = match cors_layer(&state.cors_allowed_origins) {
        Some(cors) => dicomweb_routes.layer(cors),
        None => dicomweb_routes,
    };

    let mut router = Router::new()
        .route("/health", get(http::handlers::get_health))
        .nest(&mount_path, dicomweb_routes);

    if let Some(raw_path) = fhir_path {
        let fhir_mount = normalize_fhir_path(raw_path);
        let fhir_routes = crate::fhir::build_fhir_router()
            .route_layer(middleware::from_fn_with_state(Arc::clone(&state), crate::fhir::audit_reads))
            .layer(middleware::from_fn_with_state(Arc::clone(&state), auth::require_auth));
        router = router.nest(&fhir_mount, fhir_routes);
        tracing::info!(path = %fhir_mount, "FHIR frontend mounted");
    }

    // On the router, not in front of it: it classifies by the matched route.
    // SEND-RS, OPTIONS, capabilities and health pass through unmeasured.
    let http_perf = Arc::new(perf::HttpPerf {
        recorder: Arc::clone(&state.gateway.perf),
        via: state.backend.label(),
        fhir_mount: fhir_path.map(normalize_fhir_path),
    });
    let router = router
        .layer(middleware::from_fn_with_state(Arc::clone(&state), track_http_request))
        .layer(middleware::from_fn_with_state(http_perf, perf::measure_request));

    // Inside TraceLayer so shed requests are still traced, outside the in-flight
    // counter so a shed request is never counted as work in progress.
    let router = match limits {
        Some(limits) => router.layer(middleware::from_fn_with_state(limits, limit_concurrency)),
        None => router,
    };

    // Outside the limits, so the Associations tab also lists shed requests.
    let request_log = Arc::new(request_log::RequestLog {
        gateway: Arc::clone(&state.gateway),
        fhir_mount: fhir_path.map(normalize_fhir_path),
    });
    let router = router.layer(middleware::from_fn_with_state(request_log, request_log::record_request));

    router
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// CORS for the listed origins only; `None` (no headers at all) without any.
/// An origin that is not a valid header value is logged and left out.
fn cors_layer(origins: &[String]) -> Option<tower_http::cors::CorsLayer> {
    use axum::http::{HeaderName, HeaderValue, Method};
    use tower_http::cors::{AllowOrigin, CorsLayer};
    let origins: Vec<HeaderValue> = origins
        .iter()
        .map(|o| o.trim().trim_end_matches('/'))
        .filter(|o| !o.is_empty())
        .filter_map(|o| match HeaderValue::from_str(o) {
            Ok(value) if o != "*" => Some(value),
            _ => {
                warn!(origin = %o, "Ignoring cors_allowed_origins entry: not an origin");
                None
            }
        })
        .collect();
    if origins.is_empty() {
        return None;
    }
    info!(origins = origins.len(), "DICOMweb CORS enabled");
    Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
            .allow_headers([header::AUTHORIZATION, header::ACCEPT, header::CONTENT_TYPE])
            .expose_headers([
                header::CONTENT_TYPE,
                header::CONTENT_LENGTH,
                header::CONTENT_LOCATION,
                header::LOCATION,
                header::RETRY_AFTER,
                HeaderName::from_static("warning"),
            ])
            .max_age(std::time::Duration::from_secs(600)),
    )
}

/// Register `path` with the handlers of its enabled services, plus OPTIONS.
///
/// A path none of whose services is enabled is not registered at all, so it
/// answers 404 as on a server without them; one that keeps some answers the
/// others with 405.
fn add_route<const N: usize>(
    router: Router<Arc<AppState>>,
    path: &str,
    methods: [(bool, MethodRouter<Arc<AppState>>); N],
    options: MethodRouter<Arc<AppState>>,
) -> Router<Arc<AppState>> {
    let enabled = methods
        .into_iter()
        .filter_map(|(enabled, handler)| enabled.then_some(handler))
        .reduce(MethodRouter::merge);
    match enabled {
        Some(handlers) => router.route(path, handlers.merge(options)),
        None => router,
    }
}

fn normalize_fhir_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/fhir".to_string();
    }
    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }
    normalized
}

pub async fn run(
    fe_cfg: &DicomWebFrontendConfig,
    frontend: &FrontendConfig,
    fhir_path: Option<&str>,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    AppState::start_cleanup_task(&state);
    let limits = RequestLimits::from_config(fe_cfg);
    info!(
        max_concurrent_requests = fe_cfg.max_concurrent_requests,
        per_client = ?fe_cfg.per_client_cap(),
        "DICOMWeb frontend request limits"
    );
    let router = build_router(Arc::clone(&state), &fe_cfg.path, fhir_path, limits);
    // Refused TLS handshakes are node authentication failures (plan 43).
    let audit = state.gateway.audit().cloned();
    let addr = fe_cfg.socket_addr()?;

    let tls = match frontend_tls::for_listener(frontend, FrontendListener::DicomWeb)? {
        ServerTls::Enabled { config, client_auth } => Some((config, client_auth)),
        ServerTls::MaterialMissing => {
            warn!(
                addr = %addr,
                "DICOMWeb frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to HTTP"
            );
            None
        }
        ServerTls::Disabled => None,
    };

    let scheme = wado::bulk::ListenerScheme(if tls.is_some() { "https" } else { "http" });
    let router = router.layer(Extension(scheme));

    if let Some((tls_cfg, client_auth)) = tls {
        let tls = RustlsConfig::from_config(tls_cfg);
        info!(addr = %addr, client_auth = client_auth.as_str(), "DICOMWeb server listening (HTTPS)");
        let handle = axum_server::Handle::new();
        let shutdown_handle = handle.clone();
        tokio::spawn(async move {
            loop {
                if shutdown.changed().await.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            info!("DICOMWeb server shutting down");
            shutdown_handle.graceful_shutdown(None);
        });
        // TCP_NODELAY on every connection, as for DIMSE: a response ends with a
        // small final write (the last chunk), which Nagle's algorithm would
        // otherwise hold back for the client's delayed ACK — ~40 ms after the
        // gateway considers the response sent.
        axum_server::bind(addr)
            .acceptor(frontend_tls::PeerCertificateAcceptor::new(
                RustlsAcceptor::new(tls).acceptor(NoDelayAcceptor),
                audit,
            ))
            .handle(handle)
            .serve(router.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .with_context(|| format!("DICOMWeb listener on {addr}"))?;
    } else {
        // Bound before it is announced: "listening" in the log has to mean the
        // port is actually taken, or a failure here reads as a server that came
        // up and then vanished.
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .with_context(|| format!("Cannot bind the DICOMWeb listener to {addr}"))?;
        info!(addr = %addr, "DICOMWeb server listening (HTTP)");
        let listener = listener.tap_io(|tcp| {
            if let Err(e) = tcp.set_nodelay(true) {
                debug!(error = %e, "Could not set TCP_NODELAY on a DICOMWeb connection");
            }
        });
        axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                loop {
                    if shutdown.changed().await.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                info!("DICOMWeb server shutting down");
            })
            .await?;
    }

    info!("DICOMWeb server stopped");
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod json_tests;

