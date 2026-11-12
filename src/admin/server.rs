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
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{ConnectInfo, Extension, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{sse::{Event, KeepAlive, Sse}, Html, IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Form, Json, Router,
};
use axum::serve::ListenerExt;
use axum_server::{
    accept::NoDelayAcceptor,
    tls_rustls::{RustlsAcceptor, RustlsConfig},
};
use futures_util::{stream, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;
use anyhow::Context;
use tracing::{debug, error, info, warn};

use dicom_gateway::{
    observe_client::SubscriptionDto,
    snapshot::{Hello, OpRequestsDto, PerfReportDto, Snapshot, PROTOCOL_VERSION},
};

use super::auth::{self, Account, LoginThrottle, SessionInfo, Sessions};
use crate::tui::{wire, GatewayState};

/// How often the live feed pushes a new snapshot.
///
/// Matches the TUI's own refresh: fast enough that a transfer appears while the
/// operator is still watching for it, slow enough that a browser left open all
/// day costs nothing measurable.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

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
    fn login_required(&self) -> bool {
        !self.accounts.is_empty()
    }

    /// Cookies may only be marked `Secure` where the listener speaks TLS;
    /// marking them so on plain HTTP would stop the browser returning them.
    fn secure_cookies(&self) -> bool {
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
        .route("/login", get(login_page).post(login_submit))
        .route("/logout", post(logout))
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
        .route("/assets/app.js", get(app_js))
        .route("/assets/config.js", get(config_js))
        .route("/assets/clients.js", get(clients_js))
        .route("/assets/style.css", get(style_css))
        .route("/health", get(health))
        .route("/api/hello", get(api_hello))
        .route("/api/snapshot", get(api_snapshot))
        .route("/api/events", get(api_events))
        .route("/api/sop-class", get(api_sop_class))
        .route("/api/assocs/{id}", get(super::assoc_routes::api_assoc))
        .route("/api/http-requests", get(super::http_request_routes::api_http_requests))
        .route("/api/http-requests/{id}", get(super::http_request_routes::api_http_request))
        .route("/api/subscriptions", get(api_subscriptions))
        .route("/api/subscriptions/{id}", delete(api_delete_subscription))
        .route("/api/perf", get(api_perf))
        .route("/api/perf/ops/{seq}/requests", get(api_perf_op_requests))
        .route("/api/perf/reset", post(api_perf_reset))
        .route("/api/perf/recording", post(api_perf_recording))
        .route("/api/sop-classes", get(super::sop_class_routes::api_sop_classes))
        .route("/api/sop-classes/forget", post(super::sop_class_routes::api_forget))
        .route("/api/log-files", get(super::log_file_routes::api_log_files))
        .route("/api/log-files/{name}", get(super::log_file_routes::api_log_file_page))
        .route("/api/log-files/{name}/download", get(super::log_file_routes::api_log_file_download));
    let router = if state.opts.allow_token_api {
        use super::token_routes::{delete_token, get_token, put_token};
        router.route("/api/backend/auth-token", get(get_token).put(put_token).delete(delete_token))
    } else {
        router
    };
    router
        .layer(middleware::from_fn_with_state(state.clone(), require_session))
        .layer(middleware::from_fn(security_headers))
        .layer(TraceLayer::new_for_http())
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
struct SessionToken(String);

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

// ── Login ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct LoginForm {
    username: String,
    password: String,
}

/// Render the login page with an optional message in its banner.
fn login_html(opts: &AdminOptions, message: &str) -> Html<String> {
    let page = include_str!("assets/login.html")
        .replace("{{name}}", &attr_escape(opts.title_name()))
        .replace("{{identity}}", &attr_escape(&opts.identity_label()));
    let banner = if message.is_empty() {
        String::new()
    } else {
        // Only this module's own static strings reach here.
        format!(r#"<p class="banner">{message}</p>"#)
    };
    Html(page.replace("<!--banner-->", &banner))
}

async fn login_page(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if !state.opts.login_required() {
        return Redirect::to("./").into_response();
    }

    let signed_in = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| auth::cookie_value(h, auth::SESSION_COOKIE))
        .and_then(|t| state.sessions.lookup(t))
        .is_some();

    if signed_in {
        return Redirect::to("./").into_response();
    }

    login_html(&state.opts, "").into_response()
}

async fn login_submit(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<LoginForm>,
) -> Response {
    if !state.opts.login_required() {
        return Redirect::to("./").into_response();
    }

    let ip = peer.ip();

    if let Some(wait) = state.throttle.locked_for(ip) {
        warn!(peer = %ip, "Admin login refused: too many failed attempts");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, wait.as_secs().max(1).to_string())],
            login_html(&state.opts, "Too many failed attempts. Try again later."),
        )
            .into_response();
    }

    if !auth::verify(&state.opts.accounts, form.username.trim(), &form.password) {
        state.throttle.record_failure(ip);
        warn!(peer = %ip, user = %form.username.trim(), "Admin login failed");
        audit_login(&state, form.username.trim(), ip, false, crate::audit::Outcome::MinorFailure);
        return (
            StatusCode::UNAUTHORIZED,
            login_html(&state.opts, "Wrong user name or password."),
        )
            .into_response();
    }

    state.throttle.record_success(ip);
    let user = form.username.trim().to_string();
    let (token, _csrf) = state.sessions.create(&user);
    info!(peer = %ip, user = %user, "Admin login");
    audit_login(&state, &user, ip, false, crate::audit::Outcome::Success);

    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "./".to_string()),
            (
                header::SET_COOKIE,
                auth::session_cookie(
                    &token,
                    state.sessions.ttl(),
                    state.opts.secure_cookies(),
                ),
            ),
        ],
    )
        .into_response()
}

/// Record an admin UI login or logout (plan 43). A refused attempt names the
/// user it claimed to be.
fn audit_login(state: &AdminState, user: &str, ip: std::net::IpAddr, logout: bool, outcome: crate::audit::Outcome) {
    if let Some(audit) = state.gateway.audit() {
        audit.user_authentication(crate::audit::Actor::person(user, Some(ip.to_string())), logout, outcome);
    }
}

async fn logout(State(state): State<AdminState>, req: Request) -> Response {
    if let Some(SessionToken(token)) = req.extensions().get::<SessionToken>() {
        state.sessions.remove(token);
    }
    if let Some(session) = req.extensions().get::<SessionInfo>() {
        info!(user = %session.user, "Admin logout");
        if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
            audit_login(&state, &session.user, peer.ip(), true, crate::audit::Outcome::Success);
        }
    }

    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "login".to_string()),
            (
                header::SET_COOKIE,
                auth::clearing_cookie(state.opts.secure_cookies()),
            ),
        ],
    )
        .into_response()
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

async fn app_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("assets/app.js"),
    )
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

async fn style_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("assets/style.css"),
    )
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

// ── Live state ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct Cursors {
    #[serde(default)]
    since_log_seq: u64,
    #[serde(default)]
    since_xfer_seq: u64,
}

fn hello(state: &AdminState) -> Hello {
    Hello {
        proto: PROTOCOL_VERSION,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        started_unix: state.started_unix,
        instance: state.opts.instance.clone(),
        allow_control: state.opts.allow_control,
        cfg: wire::config_to_dto(&state.gateway.cfg),
    }
}

async fn api_hello(State(state): State<AdminState>) -> Json<Hello> {
    Json(hello(&state))
}

async fn api_snapshot(
    State(state): State<AdminState>,
    Query(cursors): Query<Cursors>,
) -> Json<Snapshot> {
    let mut snapshot = wire::capture(
        &state.gateway,
        cursors.since_log_seq,
        cursors.since_xfer_seq,
    );
    snapshot.closed_scp_assocs = wire::closed_scp_assocs(&state.gateway);
    Json(snapshot)
}

/// Cursor state carried across one client's live feed.
struct Feed {
    state: AdminState,
    log_seq: u64,
    xfer_seq: u64,
    /// Session this feed belongs to, re-checked on every tick.
    ///
    /// A stream opened once would otherwise outlive the session that opened
    /// it: the middleware only runs at connect time, and this connection stays
    /// open for as long as the tab does.
    token: Option<String>,
}

/// Server-sent events: one `hello`, then a `snapshot` every [`POLL_INTERVAL`].
///
/// Each snapshot carries only what is newer than the cursors the feed already
/// delivered, and the high-water marks alongside — so a client whose connection
/// stalled long enough to fall out of the ring buffer can tell it has a gap
/// instead of rendering a plausible but incomplete history.
async fn api_events(
    State(state): State<AdminState>,
    Query(cursors): Query<Cursors>,
    req: Request,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let greeting = Event::default()
        .event("hello")
        .json_data(hello(&state))
        .unwrap_or_else(|e| Event::default().event("error").data(e.to_string()));

    let token = req
        .extensions()
        .get::<SessionToken>()
        .map(|SessionToken(t)| t.clone());

    let feed = Feed {
        state,
        log_seq: cursors.since_log_seq,
        xfer_seq: cursors.since_xfer_seq,
        token,
    };

    let snapshots = stream::unfold(feed, |mut feed| async move {
        // Checked before sleeping as well as during: a receiver cloned after
        // the signal fired would otherwise wait a full interval to notice.
        if *feed.state.stop_rx.borrow() {
            return None;
        }
        tokio::select! {
            _ = feed.state.stop_rx.changed() => return None,
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }

        if feed.state.opts.login_required() {
            let alive = feed
                .token
                .as_deref()
                .and_then(|t| feed.state.sessions.lookup(t))
                .is_some();
            if !alive {
                debug!("Admin live feed closed: session expired");
                return None;
            }
        }

        let mut snapshot = wire::capture(&feed.state.gateway, feed.log_seq, feed.xfer_seq);
        snapshot.closed_scp_assocs = wire::closed_scp_assocs(&feed.state.gateway);
        feed.log_seq = snapshot.log_seq;
        feed.xfer_seq = snapshot.xfer_seq;

        let event = match Event::default().event("snapshot").json_data(&snapshot) {
            Ok(event) => event,
            Err(e) => {
                // Unreachable for these types; ending the feed is better than
                // looping on an error the client cannot act on.
                debug!(error = %e, "Cannot encode admin snapshot; ending feed");
                return None;
            }
        };
        Some((Ok(event), feed))
    });

    Sse::new(stream::once(async move { Ok(greeting) }).chain(snapshots))
        .keep_alive(KeepAlive::default())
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

// ── Performance ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize)]
struct PerfCursors {
    #[serde(default)]
    since_op_seq: u64,
    #[serde(default)]
    since_assoc_seq: u64,
    #[serde(default)]
    generation: u64,
    /// Client ids to summarise the operations of, separated by `\` — the one
    /// character neither an AE title nor an address or host name contains.
    #[serde(default)]
    clients: String,
}

/// Timings for the Performance tab: records newer than the cursors, plus the
/// current aggregates.
///
/// Fetched by the tab while it is open rather than pushed through the live
/// feed, which every open page receives every second whatever tab it shows.
async fn api_perf(
    State(state): State<AdminState>,
    Query(cursors): Query<PerfCursors>,
) -> Json<PerfReportDto> {
    let clients: Vec<String> =
        cursors.clients.split('\\').filter(|id| !id.is_empty()).map(str::to_string).collect();
    Json(state.gateway.perf.report_for(
        cursors.since_op_seq,
        cursors.since_assoc_seq,
        cursors.generation,
        &clients,
    ))
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct PerfGeneration {
    #[serde(default)]
    generation: u64,
}

/// The DICOMweb backend requests of one operation, for its detail dialog.
///
/// Fetched when the dialog opens rather than carried in the 2 s poll, which
/// would otherwise repeat up to fifty rows per operation. 404 once the
/// operation has left the ring or the measurements were reset since
/// `generation`.
async fn api_perf_op_requests(
    State(state): State<AdminState>,
    Path(seq): Path<u64>,
    Query(query): Query<PerfGeneration>,
) -> Result<Json<OpRequestsDto>, StatusCode> {
    state
        .gateway
        .perf
        .op_requests(seq, query.generation)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

/// Discard every measurement, so a benchmark run starts from nothing.
///
/// CSRF-checked by `require_session` like every other POST. Not gated on
/// `allow_control`: it removes measurements, never data.
async fn api_perf_reset(State(state): State<AdminState>, req: Request) -> StatusCode {
    let who = req
        .extensions()
        .get::<SessionInfo>()
        .map(|s| s.user.clone())
        .unwrap_or_else(|| "(no login configured)".to_string());
    state.gateway.perf.reset();
    info!(user = %who, "Performance measurements reset from the admin UI");
    StatusCode::NO_CONTENT
}

#[derive(Debug, Deserialize)]
struct RecordingChange {
    kind: String,
    recorded: bool,
}

/// Switch recording of one operation kind on or off until the next restart.
///
/// `[performance] exclude` decides again at startup. This is for "measure the
/// change feed for a minute" without the restart a configuration save causes,
/// which would also discard everything measured so far. Gated like reset.
async fn api_perf_recording(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Json(change): Json<RecordingChange>,
) -> Result<StatusCode, ApiError> {
    let kind = crate::perf::OpKind::from_id(&change.kind).ok_or_else(|| {
        ApiError::new(StatusCode::BAD_REQUEST, format!("unknown operation kind: {}", change.kind))
    })?;
    state.gateway.perf.set_recorded(kind, change.recorded);
    let who = session
        .map(|Extension(s)| s.user)
        .unwrap_or_else(|| "(no login configured)".to_string());
    info!(
        user = %who,
        kind = kind.id(),
        recorded = change.recorded,
        "Performance recording changed from the admin UI until restart"
    );
    Ok(StatusCode::NO_CONTENT)
}

// ── FHIR subscriptions ────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
struct Subscriptions {
    items: Vec<SubscriptionDto>,
}

async fn api_subscriptions(
    State(state): State<AdminState>,
) -> Result<Json<Subscriptions>, ApiError> {
    let store = state
        .gateway
        .archive_store
        .get()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "archive backend not configured"))?;

    let rows = store
        .list_subscriptions()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot list subscriptions: {e}")))?;

    Ok(Json(Subscriptions {
        items: rows
            .into_iter()
            .map(|r| SubscriptionDto {
                id: r.id,
                status: r.status,
                criteria: r.criteria,
                reason: r.reason,
                endpoint: r.endpoint,
                payload_type: r.payload_type,
                headers: r.headers,
                created_at: r.created_at,
                error_message: r.error_message,
            })
            .collect(),
    }))
}

async fn api_delete_subscription(
    State(state): State<AdminState>,
    Path(id): Path<String>,
    req: Request,
) -> Result<StatusCode, ApiError> {
    if !state.opts.allow_control {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "read-only — set [observe] allow_control = true to permit deletion",
        ));
    }
    let who = req
        .extensions()
        .get::<SessionInfo>()
        .map(|s| s.user.clone())
        .unwrap_or_else(|| "(no login configured)".to_string());

    let store = state
        .gateway
        .archive_store
        .get()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "archive backend not configured"))?;

    match store.delete_subscription(&id) {
        Ok(true) => {
            info!(subscription = %id, user = %who, "FHIR subscription deleted from the admin UI");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("no such subscription: {id}"),
        )),
        Err(e) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("cannot delete subscription: {e}"),
        )),
    }
}

#[cfg(test)]
mod audit_tests {
    use std::sync::Arc;

    use super::super::auth::{hash_password, Account};
    use super::super::sop_class_routes::tests::{gateway, serve};
    use crate::audit::{context::AuditContext, Actor, AuditSink, EventKind, Outcome};

    /// A wrong password and a right one: two User Authentication records,
    /// each naming the user claimed and the address it came from.
    #[tokio::test(flavor = "multi_thread")]
    async fn logins_are_audited_with_their_outcome() {
        let gateway = gateway();
        let (sink, mut rx) = AuditSink::channel(16);
        gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
        let accounts = vec![Account { name: "op".to_string(), hash: hash_password("right").unwrap() }];
        let addr = serve(gateway, accounts).await;

        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        for password in ["wrong", "right"] {
            client
                .post(format!("http://{addr}/login"))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(format!("username=op&password={password}"))
                .send()
                .await
                .unwrap();
        }

        let outcomes: Vec<(Outcome, bool, String, Option<String>)> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| match e.kind {
                EventKind::UserAuthentication { outcome, logout, user, .. } => (outcome, logout, user.user_id, user.address),
                other => panic!("{other:?}"),
            })
            .collect();
        let local = Some("127.0.0.1".to_string());
        assert_eq!(
            outcomes,
            [
                (Outcome::MinorFailure, false, "op".to_string(), local.clone()),
                (Outcome::Success, false, "op".to_string(), local),
            ]
        );
    }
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
