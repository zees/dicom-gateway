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
//! Archive browser: a read-only page that searches the local archive.
//!
//! Served on a listener of its own (`[archive] browser_bind_addr`), apart from
//! both the admin UI — browsing patient data is not administering the gateway
//! — and the DICOMweb frontend, which is the internet-facing surface, enforces
//! JWTs on the archive, and does not exist at all on a DIMSE-only instance.
//!
//! The page speaks QIDO-RS to this listener, which answers a search-only subset
//! (`/dicomweb/studies/…`) through the same code as the frontend's QIDO-RS,
//! over the same archive store. Its requests are deliberately not recorded in
//! the Performance tab or the requests list: browsing the gateway's traffic
//! from beside it would pollute the numbers being watched.
//!
//! It also sends: the selected studies, series or instances go to a target
//! typed into the page, by C-STORE or STOW-RS (see [`send`]).
//!
//! No login and no TLS yet: this is a test feature. The address is loopback by
//! default, and while it is, only requests addressed to a loopback name are
//! answered, so a web page cannot read the archive by DNS rebinding.

mod delete;
mod dump;
mod image;
mod send;
mod sizes;

use std::{net::SocketAddr, sync::Arc};

use anyhow::Context;
use axum::{
    extract::{Path, Query, RawQuery, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use axum::serve::ListenerExt;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::{
    backend::Backend,
    config::Config,
    dicomweb::server::qido::{
        handlers::{dicom_json_response, run_cfind},
        params::{
            add_query_keys, build_instance_identifier, build_series_identifier, build_study_identifier,
            InstanceQueryParams, Page, SeriesQueryParams, StudyQueryParams,
        },
    },
    error::GatewayError,
    perf::OpMeter,
    tui::GatewayState,
};

/// Most matches one search returns, whatever the page asks for.
///
/// A search with no parameters matches every study in the archive; without a
/// ceiling that is the whole archive in one JSON array.
const MAX_RESULTS: usize = 2000;

/// What the listener needs from the configuration, resolved before the
/// configuration is handed to the frontend.
pub struct BrowserOptions {
    addr: SocketAddr,
    send: send::SendSettings,
    /// `[archive] allow_delete`, which governs the DICOMweb DELETE too.
    allow_delete: bool,
    /// Where this instance serves WADO-RS, for the page's "Create URL".
    wado: Option<WadoLink>,
    /// The configuration's `name`, when it sets one.
    name: Option<String>,
    /// `[render]`: whether and how big frames are rendered.
    render: crate::config::RenderConfig,
}

/// This instance's WADO-RS endpoint, as a URL would name it.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct WadoLink {
    scheme: &'static str,
    /// `None` when the frontend listens on every interface: the page then
    /// uses the host name it was itself opened with.
    host: Option<String>,
    port: u16,
    path: String,
    /// Whether a request needs a bearer token (`[auth]` is configured).
    auth: bool,
}

/// The WADO-RS endpoint of the DICOMweb frontend, or `None` when this instance
/// has none: DIMSE-only, or WADO switched off.
fn wado_link(config: &Config) -> Option<WadoLink> {
    use crate::config::{DicomWebService, FrontendMode};

    if !matches!(config.frontend.mode, FrontendMode::DicomWeb | FrontendMode::Both) {
        return None;
    }
    let dicomweb = config.frontend.dicomweb.as_ref()?;
    if !dicomweb.service_enabled(DicomWebService::Wado) {
        return None;
    }
    let addr = dicomweb.socket_addr().ok()?;
    let host = match addr.ip() {
        ip if ip.is_unspecified() => None,
        std::net::IpAddr::V6(ip) => Some(format!("[{ip}]")),
        ip => Some(ip.to_string()),
    };
    Some(WadoLink {
        scheme: if config.frontend.dicomweb_tls_enabled() { "https" } else { "http" },
        host,
        port: addr.port(),
        path: crate::dicomweb::server::normalize_mount_path(&dicomweb.path),
        auth: config.auth.is_some(),
    })
}

/// Resolve the listener's options, or `None` when the browser must not run.
pub fn prepare(config: &Config) -> Option<BrowserOptions> {
    let archive = config.archive_browser()?;
    match archive.browser_socket_addr() {
        Ok(addr) => Some(BrowserOptions {
            addr,
            send: send::SendSettings::from_config(config),
            allow_delete: archive.allow_delete,
            wado: wado_link(config),
            name: config.display_name(),
            render: config.render.clone(),
        }),
        Err(e) => {
            error!(error = %e, "Archive browser not started");
            None
        }
    }
}

#[derive(Clone)]
struct BrowserState {
    gateway: Arc<GatewayState>,
    /// What the page title calls this instance: its `name`, else its instance name.
    title_name: Arc<str>,
    /// `name · config.toml`, or just the file name when there is no name.
    identity: Arc<str>,
    send: Arc<send::SendSettings>,
    jobs: Arc<send::Jobs>,
    allow_delete: bool,
    /// The page's WADO-RS link settings, as JSON for its `<meta>`.
    wado_json: Arc<str>,
    /// `Host` values answered while bound to loopback; `None` answers any.
    allowed_hosts: Option<Arc<[String]>>,
    renderer: Arc<crate::render::Renderer>,
}

impl BrowserState {
    /// The archive to search. Absent until the frontend has opened the store,
    /// which happens after this listener is up.
    fn backend(&self) -> Option<Backend> {
        self.gateway
            .archive_store
            .get()
            .map(|store| Backend::LocalArchive(Arc::clone(store)))
    }
}

/// Start the browser listener. Runs until `stop_rx` signals shutdown.
///
/// Failure to bind is logged and otherwise ignored: the gateway never refuses
/// to serve DICOM because a page could not start.
pub fn spawn(
    opts: BrowserOptions,
    config_path: &std::path::Path,
    gateway: Arc<GatewayState>,
    stop_rx: watch::Receiver<bool>,
) {
    let addr = opts.addr;
    let allowed_hosts = addr.ip().is_loopback().then(|| loopback_hosts(addr.port()).into());
    let state = BrowserState {
        gateway,
        title_name: opts.name.clone().unwrap_or_else(|| crate::config::instance_name(config_path)).into(),
        identity: match &opts.name {
            Some(name) => format!("{name} · {}", crate::config::config_file_name(config_path)),
            None => crate::config::config_file_name(config_path),
        }
        .into(),
        send: Arc::new(opts.send),
        jobs: Arc::default(),
        allow_delete: opts.allow_delete,
        wado_json: serde_json::to_string(&opts.wado).unwrap_or_else(|_| "null".into()).into(),
        allowed_hosts,
        renderer: Arc::new(crate::render::Renderer::new(&opts.render)),
    };

    tokio::spawn(async move {
        if let Err(e) = serve(addr, state, stop_rx).await {
            error!(
                addr = %addr,
                error = %format!("{e:#}"),
                "Archive browser could not start — the gateway keeps running"
            );
        }
    });
}

async fn serve(
    addr: SocketAddr,
    state: BrowserState,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot bind the archive browser to {addr}"))?
        .tap_io(|tcp| {
            if let Err(e) = tcp.set_nodelay(true) {
                debug!(error = %e, "Could not set TCP_NODELAY on an archive browser connection");
            }
        });

    let url = format!("http://{addr}/");
    if addr.ip().is_loopback() {
        info!(url = %url, "Archive browser listening (no login — loopback only)");
    } else {
        warn!(
            url = %url,
            "Archive browser listening across the network WITHOUT a login or TLS — \
             anyone who can reach this port can read every study in the archive"
        );
    }

    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            loop {
                if shutdown.changed().await.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            info!("Archive browser shutting down");
        })
        .await?;

    info!("Archive browser stopped");
    Ok(())
}

fn router(state: BrowserState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/assets/browser.js", get(browser_js))
        .route("/assets/browser.css", get(browser_css))
        .route("/api/sop-class", get(sop_class))
        .route("/dicomweb/studies", get(search_studies))
        .route("/dicomweb/studies/{study}/series", get(search_series))
        .route("/dicomweb/studies/{study}/series/{series}/instances", get(search_instances))
        .route("/api/instances/{sop}/dump", get(dump::get_dump))
        .route("/api/instances/{sop}/image", get(image::get_image))
        .route("/api/instances/{sop}/rendered", get(image::get_rendered))
        .route("/api/sizes", post(sizes::post_sizes))
        .route("/api/delete", post(delete::post_delete))
        .route("/api/send", post(send::post_send))
        .route("/api/send/{id}", get(send::get_send))
        .route_layer(middleware::from_fn_with_state(state.clone(), audit_views))
        .layer(middleware::from_fn_with_state(state.clone(), check_host))
        .layer(middleware::from_fn(security_headers))
        .with_state(state)
}

// ── Middleware ────────────────────────────────────────────────────────────────

/// Who the archive browser's records name: it has no login and is
/// loopback-only, so it is known as itself.
fn browser_actor() -> crate::audit::Actor {
    crate::audit::Actor::process("archive browser".to_string())
}

/// The SOP Instance UID a view route (`/api/instances/{sop}/dump|image|rendered`)
/// shows.
fn viewed_instance(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/api/instances/")?;
    let (sop, view) = rest.split_once('/')?;
    matches!(view, "dump" | "image" | "rendered").then_some(sop).filter(|s| !s.is_empty())
}

/// Record what the page looks at (plan 43): searches as Query, an instance's
/// dump or image as DICOM Instances Accessed (read). Deletes and sends are
/// recorded by their handlers.
async fn audit_views(State(state): State<BrowserState>, req: Request, next: Next) -> Response {
    use crate::audit::{context, DataAction, Outcome, QueryPayload};
    let (Some(audit), Some(store)) = (state.gateway.audit().cloned(), state.gateway.archive_store.get().cloned()) else {
        return next.run(req).await;
    };
    let path = req.uri().path().to_string();
    let query = req.uri().path_and_query().map_or_else(|| path.clone(), |pq| pq.to_string());
    let response = next.run(req).await;
    let outcome = if response.status().is_success() { Outcome::Success } else { Outcome::SeriousFailure };

    if path.starts_with("/dicomweb/") {
        let parties = context::Parties::new(&audit, browser_actor(), None, None);
        let payload = QueryPayload { bytes: query.into_bytes(), transfer_syntax: None };
        parties.query(context::QUERY_SOP_CLASS, payload, None, outcome, false);
    } else if let Some(sop) = viewed_instance(&path) {
        let filters = crate::archive::CfindFilters { sop_instance_uid: Some(sop.to_string()), ..Default::default() };
        let found = tokio::task::spawn_blocking(move || {
            let row = store.find_instances(&filters).ok()?.into_iter().next()?;
            let mut study = context::archived_study(&store, &row.study_instance_uid);
            study.sop_classes.insert(row.sop_class_uid, 1);
            Some(study)
        });
        if let Ok(Some(study)) = found.await {
            audit.accessed(browser_actor(), DataAction::Read, outcome, vec![study]);
        }
    }
    response
}

/// Every name a browser on this machine may use for a loopback listener.
fn loopback_hosts(port: u16) -> Vec<String> {
    let names = ["127.0.0.1", "localhost", "[::1]"];
    let mut hosts: Vec<String> = names.iter().map(|host| format!("{host}:{port}")).collect();
    // A browser leaves the default port out of `Host`.
    if port == 80 {
        hosts.extend(names.iter().map(|host| host.to_string()));
    }
    hosts
}

/// Refuse a request addressed to any other name while bound to loopback.
///
/// Without a login, the only thing keeping a web page the operator has open
/// from reading this listener is the browser's same-origin rule, and DNS
/// rebinding defeats that: the attacker's name resolves to 127.0.0.1, but the
/// `Host` header still carries the attacker's name.
async fn check_host(State(state): State<BrowserState>, req: Request, next: Next) -> Response {
    if let Some(allowed) = &state.allowed_hosts {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !allowed.contains(&host) {
            warn!(host = %host, "Archive browser refused a request for a foreign host name");
            return (StatusCode::MISDIRECTED_REQUEST, "unknown host").into_response();
        }
    }
    next.run(req).await
}

/// The admin UI's policy: everything from this origin, nothing cached —
/// unless the handler says otherwise, as rendered images do.
async fn security_headers(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; img-src 'self' data:; base-uri 'none'; \
             form-action 'self'; frame-ancestors 'none'",
        ),
    );
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    res
}

// ── Page ──────────────────────────────────────────────────────────────────────

async fn index(State(state): State<BrowserState>) -> Html<String> {
    Html(
        include_str!("assets/index.html")
            .replace("{{name}}", &html_escape(&state.title_name))
            .replace("{{identity}}", &html_escape(&state.identity))
            .replace("{{allow_delete}}", if state.allow_delete { "true" } else { "false" })
            .replace("{{wado}}", &html_escape(&state.wado_json)),
    )
}

/// Whether a state-changing request comes from this page.
///
/// Its JSON body already needs a CORS preflight, which this listener never
/// answers; a foreign `Origin` is refused as well, in case a browser ever lets
/// one through.
fn same_origin(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or_default();
    origin == format!("http://{host}")
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn browser_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("assets/browser.js"),
    )
}

async fn browser_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("assets/browser.css"),
    )
}

#[derive(Deserialize)]
struct SopClassQuery {
    uid: String,
}

#[derive(Serialize)]
struct SopClassAnswer {
    name: String,
}

/// Standard name of a SOP class; empty for a private one.
async fn sop_class(Query(q): Query<SopClassQuery>) -> Json<SopClassAnswer> {
    use dicom_core::dictionary::UidDictionary;
    use dicom_dictionary_std::StandardSopClassDictionary;

    let name = StandardSopClassDictionary
        .by_uid(q.uid.trim())
        .map(|e| e.name.to_string())
        .unwrap_or_default();
    Json(SopClassAnswer { name })
}

// ── QIDO-RS ───────────────────────────────────────────────────────────────────

async fn search_studies(
    State(state): State<BrowserState>,
    Query(params): Query<StudyQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    let identifier = add_query_keys(build_study_identifier(&params), raw.as_deref());
    search(&state, identifier, params.page()).await
}

async fn search_series(
    State(state): State<BrowserState>,
    Path(study): Path<String>,
    Query(params): Query<SeriesQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    let identifier = add_query_keys(build_series_identifier(&study, &params), raw.as_deref());
    search(&state, identifier, params.page()).await
}

async fn search_instances(
    State(state): State<BrowserState>,
    Path((study, series)): Path<(String, String)>,
    Query(params): Query<InstanceQueryParams>,
    RawQuery(raw): RawQuery,
) -> Response {
    let identifier = add_query_keys(build_instance_identifier(&study, &series, &params), raw.as_deref());
    search(&state, identifier, params.page()).await
}

/// `identifier` is the search's, or why it cannot be made.
async fn search(state: &BrowserState, identifier: Result<Vec<u8>, GatewayError>, page: Page) -> Response {
    let identifier = match identifier {
        Ok(identifier) => identifier,
        Err(e) => return e.into_response(),
    };
    let Some(backend) = state.backend() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "1")],
            "the archive is not open yet",
        )
            .into_response();
    };

    let page = capped(page);
    // A meter of its own that nothing records: see the module comment.
    let started = std::time::Instant::now();
    match run_cfind(&backend, identifier, None, &OpMeter::start(), None).await {
        Ok(objects) => {
            debug!(
                matches = objects.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Archive browser search"
            );
            dicom_json_response(objects, page)
        }
        Err(e) => {
            error!(error = %e, "Archive browser search failed");
            e.into_response()
        }
    }
}

/// `page` with its limit held to [`MAX_RESULTS`].
fn capped(page: Page) -> Page {
    Page {
        limit: Some(page.limit.map_or(MAX_RESULTS, |l| l.min(MAX_RESULTS))),
        ..page
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_view_routes_name_an_instance() {
        assert_eq!(viewed_instance("/api/instances/1.2.3/dump"), Some("1.2.3"));
        assert_eq!(viewed_instance("/api/instances/1.2.3/rendered"), Some("1.2.3"));
        assert_eq!(viewed_instance("/api/instances/1.2.3/other"), None);
        assert_eq!(viewed_instance("/api/instances//image"), None);
        assert_eq!(viewed_instance("/api/send/4"), None);
    }

    #[test]
    fn an_unbounded_page_is_capped() {
        assert_eq!(capped(Page::default()).limit, Some(MAX_RESULTS));
        assert_eq!(capped(Page::new(Some(10), None)).limit, Some(10));
        assert_eq!(capped(Page::new(Some(10_000), Some(3))), Page::new(Some(MAX_RESULTS), Some(3)));
    }

    fn config(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn the_wado_link_follows_the_dicomweb_frontend() {
        let dimse_only = config("[frontend]\nmode = \"dimse\"\n[backend]\nmode = \"archive\"\n");
        assert_eq!(wado_link(&dimse_only), None);

        let everywhere = config(
            "[frontend]\nmode = \"both\"\n[frontend.dicomweb]\nbind_addr = \"0.0.0.0:5136\"\npath = \"dicom-web/\"\n\
             [backend]\nmode = \"archive\"\n",
        );
        assert_eq!(
            wado_link(&everywhere),
            Some(WadoLink { scheme: "http", host: None, port: 5136, path: "/dicom-web".into(), auth: false })
        );

        let no_wado = config(
            "[frontend]\nmode = \"dicom_web\"\n[frontend.dicomweb]\nbind_addr = \"127.0.0.1:8080\"\n\
             disabled_services = [\"wado\"]\n[backend]\nmode = \"archive\"\n",
        );
        assert_eq!(wado_link(&no_wado), None);
    }

    #[test]
    fn loopback_names_carry_the_port() {
        let hosts = loopback_hosts(8090);
        assert!(hosts.contains(&"localhost:8090".to_string()));
        assert!(hosts.contains(&"127.0.0.1:8090".to_string()));
        assert!(!hosts.contains(&"localhost".to_string()));
    }
}
