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
//! Admin UI listener: static page, JSON snapshots, and an SSE live feed.
//!
//! Deliberately a *separate* router and listener from the DICOMWeb frontend.
//! That router is the internet-facing surface, and its `require_auth` is
//! AE-title-scoped access to data, not to the gateway itself; nesting the
//! operator UI inside it would put both behind one credential.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{Query, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Json, Router,
};
use axum::serve::ListenerExt;
use axum_server::{
    accept::NoDelayAcceptor,
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use anyhow::Context;
use tracing::{error, info, warn};


use super::auth::{self, Account, LoginThrottle, SessionInfo, Sessions};
use crate::tui::GatewayState;

/// Paths reachable without a session.
///
/// `/assets` is open so the login page can style itself, and `/health` so a
/// liveness probe needs no credential. Neither reveals anything about the
/// gateway's traffic.
fn is_public(path: &str) -> bool {
    path == "/login" || path == "/health" || path.starts_with("/assets/")
}

/// The fallback token API (plan 40): called by a rotator script, which has no
/// browser session, so it needs neither a login nor the CSRF header. Kept apart
/// from [`is_public`] so the unauthenticated *write* API stays its own idea.
///
/// No web page can reach it through the operator's browser: `PUT` and `DELETE`
/// with a JSON body are not CORS-simple, and this listener answers no
/// preflight; `GET` reveals no token. Served only with `allow_token_api`.
fn is_machine_api(path: &str) -> bool {
    path == "/api/backend/auth-token"
}

#[derive(Debug, Clone)]
pub struct AdminOptions {
    pub instance: String,
    /// The configuration's `name`, when it sets one.
    pub name: Option<String>,
    pub addr: SocketAddr,
    /// `"http"` or `"https"` — carried so the listener can log the URL it
    /// actually answers on, rather than an address whose scheme the operator
    /// has to infer.
    pub scheme: &'static str,
    /// `None` serves plain HTTP, which the refusal rules only permit on
    /// loopback unless `allow_network_without_tls` waives it.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    pub client_auth_required: bool,
    /// Permit state-changing commands (deleting FHIR subscriptions), from
    /// `[observe] allow_control`.
    pub allow_control: bool,
    /// Operator accounts. **Empty means no login is required** — the listener
    /// is then loopback-only by the refusal rules (unless
    /// `allow_network_without_login` waives it), and access is decided by who
    /// can open a socket on the machine, exactly as for the observe endpoint.
    pub accounts: Vec<Account>,
    pub session_ttl: Duration,
    /// The file this instance was started with — what the editor reads and
    /// writes.
    pub config_path: PathBuf,
    /// Permit the editor to write that file.
    pub allow_config_write: bool,
    /// `[admin] allow_token_api`: serve the fallback token API.
    pub allow_token_api: bool,
    /// Directories the path picker may list. Everything else is refused.
    pub browse_roots: Vec<PathBuf>,
    /// `[archive] allow_patient_edit`: the Patients page may change patients.
    pub allow_patient_edit: bool,
    /// Where this instance's log files are, for the Log tab's file viewer.
    /// Set even when `log_file` is off: files an earlier run wrote are still
    /// worth reading.
    pub log_dir: Option<PathBuf>,
    /// Whether this process writes log files, from `[log] file`.
    pub log_file: bool,
    /// Where the archive browser listens, when it is served — for the
    /// Overview's link to it.
    pub archive_browser: Option<SocketAddr>,
    /// Accounts with `audit_reader = true`: under `[atna] enforce` the only
    /// ones who may read the audit repository (plan 44).
    pub audit_readers: Vec<String>,
    /// `[atna] enforce`: reading the audit log takes an `audit_reader`
    /// login. Off, whoever may use the admin UI may read it.
    pub audit_readers_only: bool,
}

impl AdminOptions {
    /// Whether a session is needed to see anything.
    pub(super) fn login_required(&self) -> bool {
        !self.accounts.is_empty()
    }

    /// Cookies may only be marked `Secure` where the listener speaks TLS;
    /// marking them so on plain HTTP would stop the browser returning them.
    pub(super) fn secure_cookies(&self) -> bool {
        self.scheme == "https"
    }

    /// What page titles call this instance: its `name`, else its instance name.
    pub(super) fn title_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.instance)
    }

    /// What the page headers call this instance: `name · config.toml` when it
    /// has a name, else just the configuration file name.
    pub(super) fn identity_label(&self) -> String {
        let file = crate::config::config_file_name(&self.config_path);
        match &self.name {
            Some(name) => format!("{name} · {file}"),
            None => file,
        }
    }
}

#[derive(Clone)]
pub(super) struct AdminState {
    pub(super) gateway: Arc<GatewayState>,
    pub(super) opts: Arc<AdminOptions>,
    pub(super) started_unix: u64,
    pub(super) stop_rx: watch::Receiver<bool>,
    pub(super) sessions: Arc<Sessions>,
    pub(super) throttle: Arc<LoginThrottle>,
    /// CSRF token used when no login is configured.
    ///
    /// Minted once per process. There is no session to bind it to, but it is
    /// still unguessable and still only readable by fetching this page — which
    /// an attacker's origin cannot do — so the cross-origin protection holds
    /// whether or not anybody signs in.
    pub(super) open_csrf: Arc<String>,
    /// Which run of the process this is, published by `/health`.
    ///
    /// A save restarts the instance, and the page that made it has to tell the
    /// instance it is talking to apart from its successor. Liveness cannot: the
    /// port is rebound faster than a poll can catch, so the gap is invisible.
    /// An opaque value that changes with the process can, and being opaque it
    /// says nothing — not even the uptime — to whoever asks.
    pub(super) run: Arc<str>,
}

/// Start the admin listener.  Runs until `stop_rx` signals shutdown.
///
/// Failure to bind is logged and otherwise ignored, exactly as for the observe
/// endpoint: a gateway must never refuse to serve DICOM because its UI could
/// not start.
pub fn spawn(
    opts: AdminOptions,
    gateway: Arc<GatewayState>,
    stop_rx: watch::Receiver<bool>,
) {
    let addr = opts.addr;
    let sessions = Arc::new(Sessions::new(opts.session_ttl));
    if !opts.login_required() {
        let url = format!("{}://{}/", opts.scheme, addr);
        if addr.ip().is_loopback() {
            warn!(
                url = %url,
                "Admin UI has no accounts configured and is served without a login — \
                 access is limited to this machine by the loopback binding alone"
            );
        } else {
            warn!(
                url = %url,
                "Admin UI is served across the network WITHOUT a login \
                 (allow_network_without_login) — anyone who can reach this port \
                 can view transfers and edit the configuration"
            );
        }
    }
    let state = AdminState {
        gateway,
        opts: Arc::new(opts),
        started_unix: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        stop_rx,
        sessions,
        throttle: Arc::new(LoginThrottle::new()),
        open_csrf: Arc::new(auth::random_token()),
        run: auth::random_token().into(),
    };

    tokio::spawn(async move {
        if let Err(e) = serve(state).await {
            error!(
                addr = %addr,
                error = %format!("{e:#}"),
                "Admin UI could not start — the gateway keeps running. \
                 Each instance needs its own [admin] bind_addr."
            );
        }
    });
}

async fn serve(state: AdminState) -> anyhow::Result<()> {
    let addr = state.opts.addr;
    let tls = state.opts.tls.clone();
    let client_auth_required = state.opts.client_auth_required;
    let url = format!("{}://{}/", state.opts.scheme, addr);
    let mut shutdown = state.stop_rx.clone();
    let router = build_router(state);

    // Bound before anything is announced. Announcing first and binding second
    // produced a log that said "listening" and then "unavailable" on the very
    // next line, which is how two instances sharing the default port looked.
    let listener = std::net::TcpListener::bind(addr)
        .with_context(|| format!("cannot bind the admin UI to {addr}"))?;
    listener
        .set_nonblocking(true)
        .context("cannot set the admin listener non-blocking")?;

    match tls {
        Some(tls_cfg) => {
            info!(
                url = %url,
                client_auth = client_auth_required,
                "Admin UI listening"
            );
            let handle = axum_server::Handle::new();
            let shutdown_handle = handle.clone();
            tokio::spawn(async move {
                loop {
                    if shutdown.changed().await.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                info!("Admin UI shutting down");
                // Bounded, unlike the DICOMWeb frontend's: a live feed is an
                // open connection by design, so waiting for every client to
                // leave would stall shutdown behind an idle browser tab.
                shutdown_handle.graceful_shutdown(Some(Duration::from_secs(5)));
            });
            // TCP_NODELAY, as on the DICOMWeb frontend: a response's small last
            // write would otherwise wait ~40 ms for the browser's delayed ACK.
            axum_server::from_tcp(listener)
                .context("cannot adopt the admin listener")?
                .acceptor(
                    RustlsAcceptor::new(RustlsConfig::from_config(tls_cfg))
                        .acceptor(NoDelayAcceptor),
                )
                .handle(handle)
                .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                .await?;
        }
        None => {
            if addr.ip().is_loopback() {
                info!(url = %url, "Admin UI listening (no TLS — loopback only)");
            } else {
                warn!(
                    url = %url,
                    "Admin UI listening across the network WITHOUT TLS \
                     (allow_network_without_tls) — pages and any login travel in clear"
                );
            }
            let listener = tokio::net::TcpListener::from_std(listener)
                .context("cannot adopt the admin listener")?
                .tap_io(|tcp| {
                    if let Err(e) = tcp.set_nodelay(true) {
                        tracing::debug!(error = %e, "Could not set TCP_NODELAY on an admin connection");
                    }
                });
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                loop {
                    if shutdown.changed().await.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                info!("Admin UI shutting down");
            })
            .await?;
        }
    }

    info!("Admin UI stopped");
    Ok(())
}

pub(super) fn build_router(state: AdminState) -> Router {
    let router = Router::new()
        .route("/", get(index))
        .route("/login", get(super::login_routes::login_page).post(super::login_routes::login_submit))
        .route("/logout", post(super::login_routes::logout))
        .route("/config", get(super::config_routes::get_config).post(super::config_routes::post_config))
        .route("/clients", get(super::clients_routes::get_clients).post(super::clients_routes::post_clients))
        .route("/audit", get(super::audit_routes::get_audit_page))
        .route("/assets/audit.js", get(super::audit_routes::audit_js))
        .route("/api/audit/records", get(super::audit_routes::api_records))
        .route("/api/audit/records/{seq}", get(super::audit_routes::api_record))
        .route("/api/audit/verify", get(super::audit_routes::api_last_check).post(super::audit_routes::api_verify))
        .route("/patients", get(super::patients_routes::get_patients_page))
        .route("/assets/patients.js", get(super::patients_routes::patients_js))
        .route("/api/patients", get(super::patients_routes::api_patients))
        .route("/api/patients/studies", get(super::patients_routes::api_studies))
        .route("/api/patients/preview", post(super::patients_routes::api_preview))
        .route("/api/patients/ops", get(super::patients_routes::api_history).post(super::patients_routes::api_start))
        .route("/api/patients/ops/{id}", get(super::patients_routes::api_op))
        .route("/api/patients/ops/{id}/undo", post(super::patients_routes::api_undo))
        .route("/api/patients/ops/{id}/resume", post(super::patients_routes::api_resume))
        .route("/api/probe/{kind}", post(super::config_routes::post_probe))
        .route("/api/probe/{kind}/trust", post(super::config_routes::post_trust))
        .route("/api/paths", get(super::config_routes::get_paths))
        .route("/assets/config.js", get(config_js))
        .route("/assets/clients.js", get(clients_js))
        .route("/health", get(health))
        .route("/api/hello", get(super::live_routes::api_hello))
        .route("/api/shutdown", get(super::live_routes::api_shutdown))
        .route("/api/snapshot", get(super::live_routes::api_snapshot))
        .route("/api/events", get(super::live_routes::api_events))
        .route("/api/sop-class", get(api_sop_class))
        .route("/api/assocs/{id}", get(super::assoc_routes::api_assoc))
        .route("/api/http-requests", get(super::http_request_routes::api_http_requests))
        .route("/api/http-requests/{id}", get(super::http_request_routes::api_http_request))
        .route("/api/subscriptions", get(super::subscription_routes::api_subscriptions))
        .route("/api/subscriptions/{id}", delete(super::subscription_routes::api_delete_subscription))
        .route("/api/perf", get(super::perf_routes::api_perf))
        .route("/api/perf/ops/{seq}/requests", get(super::perf_routes::api_perf_op_requests))
        .route("/api/perf/reset", post(super::perf_routes::api_perf_reset))
        .route("/api/perf/recording", post(super::perf_routes::api_perf_recording))
        .route("/api/sop-classes", get(super::sop_class_routes::api_sop_classes))
        .route("/api/sop-classes/forget", post(super::sop_class_routes::api_forget))
        .route("/api/log-files", get(super::log_file_routes::api_log_files))
        .route("/api/log-files/{name}", get(super::log_file_routes::api_log_file_page))
        .route("/api/log-files/{name}/download", get(super::log_file_routes::api_log_file_download));
    let router = APP_MODULES.iter().fold(router, |router, &(name, source)| {
        router.route(&format!("/assets/{name}"), get(move || app_module(source)))
    });
    let router = STYLESHEETS.iter().fold(router, |router, &(name, source)| {
        router.route(&format!("/assets/{name}"), get(move || stylesheet(source)))
    });
    let router = if state.opts.allow_token_api {
        use super::token_routes::{delete_token, get_token, put_token};
        router.route("/api/backend/auth-token", get(get_token).put(put_token).delete(delete_token))
    } else {
        router
    };
    router
        .layer(middleware::from_fn_with_state(state.clone(), require_session))
        .layer(middleware::from_fn(security_headers))
        .layer(TraceLayer::new_for_http().make_span_with(crate::redact::request_span::<axum::body::Body>))
        .with_state(state)
}

// ── Middleware ────────────────────────────────────────────────────────────────

/// Headers that keep the page self-contained.
///
/// The content security policy is what lets the UI stay honest about having no
/// third-party code: everything it loads comes from this origin, which on an
/// isolated hospital network is the only thing that *can* load.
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
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    res
}

/// Admit a request, or send it to the login page.
///
/// Also the CSRF gate. A state-changing request must carry the session's token
/// in a header: a header no cross-origin form can set, on a server that answers
/// no CORS preflight, so another origin cannot reach these routes even in a
/// browser the operator has open on both. Where no accounts are configured
/// there is no token to compare, but the header must still be present — the
/// cross-origin protection does not depend on there being a login.
async fn require_session(
    State(state): State<AdminState>,
    mut req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if is_machine_api(&path) {
        return next.run(req).await;
    }
    let public = is_public(&path);

    let token = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|header| auth::cookie_value(header, auth::SESSION_COOKIE))
        .map(str::to_owned);

    let session = token.as_deref().and_then(|t| state.sessions.lookup(t));

    if state.opts.login_required() && !public && session.is_none() {
        return unauthenticated(&path);
    }

    let state_changing = matches!(
        *req.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );

    // An HTML form cannot set a header, so a form post carries its token in a
    // hidden field and the handler checks it; see `config_routes::csrf_ok`.
    // Everything else is posted by fetch and checks here.
    let form_post = path == "/config" || path == "/clients";

    // The login form itself is exempt too: it is posted by a browser that has
    // no session and therefore no token to send.
    if state_changing && !public && !form_post {
        let provided = req
            .headers()
            .get(auth::CSRF_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();

        let expected = match &session {
            Some(session) => session.csrf.as_str(),
            None => state.open_csrf.as_str(),
        };
        let ok = auth::constant_time_eq(provided, expected);
        if !ok {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "missing or invalid CSRF token" })),
            )
                .into_response();
        }
    }

    if let Some(session) = session {
        req.extensions_mut().insert(session);
    }
    if let Some(token) = token {
        req.extensions_mut().insert(SessionToken(token));
    }

    next.run(req).await
}

/// The session cookie's raw value, so `logout` can invalidate it.
#[derive(Clone)]
pub(super) struct SessionToken(pub(super) String);

/// A page request goes to the login form; an API request gets a 401 it can act
/// on, because redirecting `fetch` to HTML would only produce a parse error.
fn unauthenticated(path: &str) -> Response {
    if path.starts_with("/api/") {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "not signed in" })),
        )
            .into_response()
    } else {
        Redirect::to(&format!("{}login", to_root(path))).into_response()
    }
}

/// The relative way from `path` back to the UI's root, so redirects still land
/// when a reverse proxy serves the UI under a prefix it strips.
fn to_root(path: &str) -> String {
    match path.matches('/').count() {
        0 | 1 => String::new(),
        depth => "../".repeat(depth - 1),
    }
}

// ── Static assets ─────────────────────────────────────────────────────────────

async fn index(State(state): State<AdminState>, req: Request) -> Html<String> {
    let (csrf, user) = match req.extensions().get::<SessionInfo>() {
        Some(session) => (session.csrf.as_str(), session.user.as_str()),
        None => (state.open_csrf.as_str(), ""),
    };
    let opts = &state.opts;
    let file = crate::config::config_file_name(&opts.config_path);
    Html(
        include_str!("assets/index.html")
            .replace("{{csrf}}", &attr_escape(csrf))
            .replace("{{user}}", &attr_escape(user))
            .replace("{{name}}", &attr_escape(opts.title_name()))
            .replace("{{heading}}", &attr_escape(opts.name.as_deref().unwrap_or(&file)))
            .replace("{{config_file}}", &attr_escape(if opts.name.is_some() { &file } else { "" }))
            .replace("{{archive_browser}}", &opts.archive_browser.map(|a| a.to_string()).unwrap_or_default()),
    )
}

/// Escape a value going into an HTML attribute.
///
/// The account name comes from the configuration file rather than from the
/// network, but it still reaches the page as markup, and the rest of this UI
/// holds the line that nothing is interpolated unescaped.
pub(super) fn attr_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The main page's script: `app.js` and the ES modules it imports, served from
/// `assets/` so the relative imports between them resolve behind any path prefix.
const APP_MODULES: &[(&str, &str)] = &[
    ("app.js", include_str!("assets/app.js")),
    ("common.js", include_str!("assets/common.js")),
    ("live.js", include_str!("assets/live.js")),
    ("assocs.js", include_str!("assets/assocs.js")),
    ("logs.js", include_str!("assets/logs.js")),
    ("subscriptions.js", include_str!("assets/subscriptions.js")),
    ("perf.js", include_str!("assets/perf.js")),
    ("perf_clients.js", include_str!("assets/perf_clients.js")),
    ("perf_slow.js", include_str!("assets/perf_slow.js")),
    ("perf_chart.js", include_str!("assets/perf_chart.js")),
    ("sop_classes.js", include_str!("assets/sop_classes.js")),
    ("tabs.js", include_str!("assets/tabs.js")),
];

async fn app_module(source: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], source)
}

async fn config_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("assets/config.js"),
    )
}

async fn clients_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("assets/clients.js"),
    )
}

/// The admin pages' stylesheets, in the order every page links them: rules of
/// equal weight in a later file win. A page may leave one out, never reorder.
const STYLESHEETS: &[(&str, &str)] = &[
    ("style.css", include_str!("assets/style.css")),
    ("forms.css", include_str!("assets/forms.css")),
    ("main.css", include_str!("assets/main.css")),
    ("pages.css", include_str!("assets/pages.css")),
];

async fn stylesheet(source: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], source)
}

/// Liveness, plus which run of the process is answering.
///
/// The body stays `ok` for anything already watching this endpoint; the run
/// goes in a header, where only something looking for it will find it.
async fn health(State(state): State<AdminState>) -> Response {
    (
        [("x-instance-run", state.run.to_string())],
        "ok",
    )
        .into_response()
}

// ── Lookups ───────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct SopClassQuery {
    uid: String,
}

#[derive(Debug, Serialize)]
struct SopClassAnswer {
    uid: String,
    name: String,
}

/// Resolve a SOP class UID to its standard name, as the TUI's detail dialog
/// does — kept server-side so the browser needs no copy of the dictionary.
async fn api_sop_class(Query(q): Query<SopClassQuery>) -> Json<SopClassAnswer> {
    let name = sop_class_name(&q.uid);
    Json(SopClassAnswer { uid: q.uid, name })
}

/// Standard name of a SOP class; empty for a private one.
pub(super) fn sop_class_name(uid: &str) -> String {
    use dicom_core::dictionary::UidDictionary;
    use dicom_dictionary_std::StandardSopClassDictionary;

    StandardSopClassDictionary
        .by_uid(uid)
        .map(|e| e.name.to_string())
        .unwrap_or_default()
}

// ── Audit ─────────────────────────────────────────────────────────────────────

/// Record a change made through the admin UI or API as a Security Alert
/// (plan 43): `kind` says what was changed, `subject` what it applies to.
pub(super) fn audit_change(
    state: &AdminState,
    actor: crate::audit::Actor,
    kind: crate::audit::AlertKind,
    subject: &str,
    detail: String,
) {
    if let Some(audit) = state.gateway.audit() {
        let subject = crate::audit::AlertSubject::Uri(subject.to_string());
        audit.security_alert(kind, crate::audit::Outcome::Success, Some(actor), subject, detail);
    }
}

// ── Errors ────────────────────────────────────────────────────────────────────

pub(super) struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    pub(super) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self { status, message: message.into() }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::super::sop_class_routes::tests::{gateway, request, serve, OPEN_CSRF};
    use crate::perf::{BackendRequest, OpDone, OpKind, OpMeter, Outcome, RequestKind};

    #[test]
    fn a_redirect_to_the_login_climbs_back_to_the_root() {
        // Relative, so a reverse proxy may serve the UI under a prefix; an
        // unknown deeper path must not land on `/x/login`, itself a redirect.
        assert_eq!(super::to_root("/"), "");
        assert_eq!(super::to_root("/config"), "");
        assert_eq!(super::to_root("/x/y"), "../");
        assert_eq!(super::to_root("/x/y/z"), "../../");
    }

    /// Every module `app.js` imports, directly or not, is served from `assets/`:
    /// one left out of `APP_MODULES` stops the whole page from loading.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_imported_module_is_served() {
        let addr = serve(gateway(), Vec::new()).await;
        let mut todo = vec!["app.js".to_string()];
        let mut seen = std::collections::BTreeSet::new();
        while let Some(name) = todo.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let (status, body) = request(addr, "GET", &format!("/assets/{name}"), None, "").await;
            assert_eq!(status, 200, "assets/{name}");
            for line in body.lines() {
                if let Some(rest) = line.split(" from './").nth(1) {
                    todo.push(rest.trim_end_matches("';").to_string());
                }
            }
        }
        let served: std::collections::BTreeSet<_> = super::APP_MODULES.iter().map(|(n, _)| n.to_string()).collect();
        assert_eq!(seen, served, "a module is served but never imported, or the other way round");
    }

    /// Every page links the stylesheets it uses in the order of `STYLESHEETS`,
    /// each of them is served, and none is served that no page links.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_page_links_the_stylesheets_in_order() {
        let pages = [
            ("index.html", include_str!("assets/index.html")),
            ("login.html", include_str!("assets/login.html")),
            ("audit.html", include_str!("assets/audit.html")),
            ("patients.html", include_str!("assets/patients.html")),
            ("config_page.rs", include_str!("config_page.rs")),
            ("clients_page.rs", include_str!("clients_page.rs")),
        ];
        let order: Vec<&str> = super::STYLESHEETS.iter().map(|(n, _)| *n).collect();
        let mut linked = std::collections::BTreeSet::new();
        for (page, html) in pages {
            let sheets: Vec<&str> = html
                .split(r#"<link rel="stylesheet" href="assets/"#)
                .skip(1)
                .map(|rest| rest.split('"').next().unwrap())
                .collect();
            assert!(!sheets.is_empty(), "{page} links no stylesheet");
            let positions: Vec<usize> = sheets
                .iter()
                .map(|s| order.iter().position(|o| o == s).unwrap_or_else(|| panic!("{page}: {s} is not served")))
                .collect();
            assert!(positions.windows(2).all(|w| w[0] < w[1]), "{page} links {sheets:?}, out of order");
            linked.extend(sheets);
        }
        assert_eq!(linked, order.iter().copied().collect(), "a stylesheet is served but no page links it");

        let addr = serve(gateway(), Vec::new()).await;
        for name in order {
            let (status, _) = request(addr, "GET", &format!("/assets/{name}"), None, "").await;
            assert_eq!(status, 200, "assets/{name}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_operations_backend_requests_are_served_until_a_reset() {
        let gateway = gateway();
        let meter = OpMeter::start();
        meter
            .backend(async {
                let mut request = BackendRequest::current(RequestKind::Qido);
                request.target("GET", "http://pacs", "http://pacs/studies", &[]);
                request.responded(200);
                request.complete();
            })
            .await;
        gateway.perf.record_op(&meter, OpDone {
            kind: OpKind::CFind, outcome: Outcome::Success, status: Some(0), via: "dicomweb", peer: "SCU".into(), assoc_id: None,
        });
        let addr = serve(gateway, Vec::new()).await;

        let (status, body) = request(addr, "GET", "/api/perf/ops/1/requests?generation=0", None, "").await;
        assert_eq!(status, 200, "{body}");
        let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(rows["requests"], 1);
        assert_eq!(rows["rows"][0]["path"], "/studies");
        assert_eq!(rows["rows"][0]["label"], "QIDO-RS");

        let (status, _) = request(addr, "GET", "/api/perf/ops/2/requests?generation=0", None, "").await;
        assert_eq!(status, 404, "no such operation");
        let (status, _) = request(addr, "POST", "/api/perf/reset", Some(OPEN_CSRF), "").await;
        assert_eq!(status, 204);
        let (status, _) = request(addr, "GET", "/api/perf/ops/1/requests?generation=0", None, "").await;
        assert_eq!(status, 404, "gone after a reset");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_operation_summary_follows_the_clients_named() {
        let gateway = gateway();
        for peer in ["A", "B", "B"] {
            gateway.perf.record_op(&OpMeter::start(), OpDone {
                kind: OpKind::CFind, outcome: Outcome::Success, status: Some(0), via: "archive", peer: peer.into(), assoc_id: None,
            });
        }
        let addr = serve(gateway, Vec::new()).await;
        let ok_count = |body: &str| -> serde_json::Value {
            let report: serde_json::Value = serde_json::from_str(body).unwrap();
            report["op_summary"][0]["total"]["ok"].clone()
        };

        let (status, body) = request(addr, "GET", "/api/perf", None, "").await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(ok_count(&body), 3);
        let (_, body) = request(addr, "GET", "/api/perf?clients=ae%3AB", None, "").await;
        assert_eq!(ok_count(&body), 2);
        let (_, body) = request(addr, "GET", "/api/perf?clients=ae%3AA%5Cae%3AB", None, "").await;
        assert_eq!(ok_count(&body), 3, "ids separated by a backslash");
    }
}
