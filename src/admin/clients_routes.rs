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
//! The Clients page (plan 31): onboarding a client, and re-issuing, revoking
//! and removing one.
//!
//! Every action goes through the configuration editor's own path — read the
//! file into a draft, change it, check it, write it — so the restart that
//! follows a save is the one that applies it. What differs is the PKI files
//! written alongside, and that an issuing action answers with the bundle
//! rather than a redirect.

use std::collections::HashMap;

use axum::{
    extract::{Extension, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use serde::Deserialize;
use tracing::{info, warn};

use dicom_gateway::{
    config_edit::{
        onboard::{self, FileWrite, Issued, KeySource, MoveDestForm, OnboardForm, PkiContext, Reissue, ReissueRequest},
        ConfigDraft,
    },
    pki::{self, GatewayCa, KeyType, PkiPaths},
};

use super::auth::SessionInfo;
use super::clients_page::{self, ClientsContext};
use super::config_page::Banner;
use super::server::{audit_change, AdminState};
use crate::audit::{Actor, AlertKind};

#[derive(Debug, Default, Deserialize)]
pub struct ClientsView {
    /// The run that wrote the file, when this get follows a save.
    #[serde(default)]
    saved: Option<String>,
}

pub async fn get_clients(
    State(state): State<AdminState>,
    Query(view): Query<ClientsView>,
    session: Option<Extension<SessionInfo>>,
) -> Response {
    let (csrf, user) = identity(&state, session.as_deref());
    let draft = match ConfigDraft::read(&state.opts.config_path) {
        Ok(draft) => draft,
        Err(e) => return unreadable(&state, &e),
    };
    let banner = view.saved.is_some().then(|| Banner {
        kind: "ok",
        text: "Saved. The instance is restarting to apply it.".to_string(),
    });
    Html(clients_page::render(&draft, &context(&state, &draft, &csrf, &user), banner.as_ref())).into_response()
}

pub async fn post_clients(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Form(fields): Form<HashMap<String, String>>,
) -> Response {
    let (csrf, user) = identity(&state, session.as_deref());
    let path = state.opts.config_path.clone();

    // A form cannot set the header the middleware checks, so the token rides
    // in the body, as on the configuration page.
    let provided = fields.get("csrf").map(String::as_str).unwrap_or_default();
    if !dicom_gateway::config_edit::constant_time_eq(provided, &csrf) {
        warn!(user = %user, "Rejected a clients post with a stale or missing token");
        return refuse(&state, &csrf, &user, "This form is no longer valid — reload the page and try again.");
    }
    if !state.opts.allow_config_write {
        return refuse(&state, &csrf, &user, "This instance does not permit configuration changes from the browser.");
    }

    let mut draft = match ConfigDraft::read(&path) {
        Ok(draft) => draft,
        Err(e) => return refuse(&state, &csrf, &user, &format!("Cannot read the configuration: {e:#}")),
    };
    let action = fields.get("action").map(String::as_str).unwrap_or_default();
    let ae_title = field(&fields, "ae_title");

    let issuing = matches!(action, "create" | "new-token" | "new-cert" | "new-bundle");
    if issuing && let Some(reason) = download_refusal(&state) {
        return refuse(&state, &csrf, &user, &format!("Not issued: {reason}."));
    }

    let paths = match pki_paths(&state) {
        Ok(paths) => paths,
        Err(e) => return refuse(&state, &csrf, &user, &e),
    };
    // Only what issues or re-signs creates the CA; revoking needs an existing one.
    let ca = if issuing || action == "server-cert" {
        match GatewayCa::ensure(&paths, state.opts.title_name()) {
            Ok((ca, created)) => {
                if created {
                    info!(user = %user, path = %paths.ca_cert.display(), "Gateway CA created");
                }
                Some(ca)
            }
            Err(e) => return refuse(&state, &csrf, &user, &format!("Cannot set up the gateway CA: {e}")),
        }
    } else {
        GatewayCa::load(&paths).ok().flatten()
    };
    let gateway_name = state.opts.title_name().to_string();
    let pki_ctx = ca.as_ref().map(|ca| PkiContext {
        config_path: &path,
        paths: &paths,
        ca,
        gateway_name: &gateway_name,
    });

    let dimse = draft.frontend.mode == 0 || draft.frontend.mode == 2;
    let dicomweb = draft.frontend.mode == 1 || draft.frontend.mode == 2;

    match action {
        "create" | "new-token" | "new-cert" | "new-bundle" => {
            let Some(pki_ctx) = pki_ctx.as_ref() else {
                return refuse(&state, &csrf, &user, "The gateway CA is not available.");
            };
            let key = match key_source(&fields) {
                Ok(key) => key,
                Err(e) => return error_page(&state, &draft, &csrf, &user, &e),
            };
            let validity = validity_days(&fields, pki::DEFAULT_CLIENT_VALIDITY_DAYS);
            let gateway_host = field(&fields, "gateway_host");
            let (issued, what) = match action {
                "create" => {
                    let form = onboard_form(&fields, key, validity);
                    (onboard::onboard(&mut draft, &form, pki_ctx), "Client created")
                }
                other => {
                    let (what, label) = match other {
                        "new-token" => (Reissue::Token, "New token"),
                        "new-cert" => (Reissue::Certificate(key), "New certificate"),
                        _ => (Reissue::Both(key), "New bundle"),
                    };
                    let san = field(&fields, "san_host");
                    let req = ReissueRequest {
                        ae_title: ae_title.clone(),
                        what,
                        validity_days: validity,
                        san: (!san.is_empty()).then_some(san),
                        dimse,
                        dicomweb,
                        gateway_host,
                    };
                    (onboard::reissue(&mut draft, &req, pki_ctx), label)
                }
            };
            let Issued { bundle, files } = match issued {
                Ok(issued) => issued,
                Err(e) => return error_page(&state, &draft_again(&state), &csrf, &user, &e),
            };
            if let Err(e) = save(&state, &mut draft, &files) {
                warn!(user = %user, client = %bundle.ae_title, error = %e, "Client material not issued: the configuration was not saved");
                return error_page(&state, &draft_again(&state), &csrf, &user, &format!("Not saved — {e}"));
            }
            // The token and the key are never logged; the serial identifies
            // what was issued.
            info!(
                user = %user,
                client = %bundle.ae_title,
                action = %action,
                serial = %bundle.serial.as_deref().unwrap_or("-"),
                token = bundle.token_issued,
                "Client material issued from the admin UI"
            );
            let detail = format!(
                "{what}: client {}, certificate serial {}, token issued: {}",
                bundle.ae_title,
                bundle.serial.as_deref().unwrap_or("-"),
                bundle.token_issued
            );
            audit_change(&state, Actor::person(&user, None), AlertKind::SecurityConfiguration, &path.display().to_string(), detail);
            let draft = draft_again(&state);
            let ctx = context(&state, &draft, &csrf, &user);
            Html(clients_page::render_issued(&bundle, &ctx, &state.run, what)).into_response()
        }

        "revoke-cert" | "remove" | "adopt" | "server-cert" => {
            let result: Result<Vec<FileWrite>, String> = match action {
                "revoke-cert" => match pki_ctx.as_ref() {
                    Some(pki_ctx) => onboard::revoke_certificate(&mut draft, &ae_title, pki_ctx),
                    None => Err("The gateway CA cannot be read, so nothing can be revoked.".to_string()),
                },
                "remove" => onboard::remove(&mut draft, &ae_title, pki_ctx.as_ref()),
                "adopt" => onboard::adopt(&mut draft, &ae_title).map(|()| Vec::new()),
                _ => match pki_ctx.as_ref() {
                    Some(pki_ctx) => onboard::issue_server_cert(&mut draft, &server_details(&fields), pki_ctx),
                    None => Err("The gateway CA is not available.".to_string()),
                },
            };
            let files = match result {
                Ok(files) => files,
                Err(e) => return error_page(&state, &draft_again(&state), &csrf, &user, &e),
            };
            if let Err(e) = save(&state, &mut draft, &files) {
                warn!(user = %user, action = %action, error = %e, "Clients page change not saved");
                return error_page(&state, &draft_again(&state), &csrf, &user, &format!("Not saved — {e}"));
            }
            info!(user = %user, client = %ae_title, action = %action, "Clients page change saved");
            let detail = format!("clients page: {action} for {ae_title}");
            audit_change(&state, Actor::person(&user, None), AlertKind::SecurityConfiguration, &path.display().to_string(), detail);
            Redirect::to(&format!("clients?saved={}", urlencode(&state.run))).into_response()
        }

        other => error_page(&state, &draft, &csrf, &user, &format!("Unknown action: {other}")),
    }
}

/// Write the PKI files, check the draft, write it — and put the files back if
/// the draft is not written after all, so a failed save leaves nothing behind
/// that the configuration does not refer to.
fn save(state: &AdminState, draft: &mut ConfigDraft, files: &[FileWrite]) -> Result<(), String> {
    let path = &state.opts.config_path;
    let written = onboard::write_files(files)?;
    let result = draft
        .check(path)
        .and_then(|()| draft.write(path))
        .map_err(|e| format!("{e:#}"));
    if result.is_err() {
        written.undo();
    }
    result
}

/// The file as it is now: after a failed action the page shows what is saved,
/// not the half-changed draft.
fn draft_again(state: &AdminState) -> ConfigDraft {
    ConfigDraft::read(&state.opts.config_path).unwrap_or_else(|_| ConfigDraft::new())
}

fn field(fields: &HashMap<String, String>, name: &str) -> String {
    fields.get(name).map(|v| v.trim().to_string()).unwrap_or_default()
}

fn checked(fields: &HashMap<String, String>, name: &str) -> bool {
    fields.contains_key(name)
}

fn validity_days(fields: &HashMap<String, String>, default: u32) -> u32 {
    field(fields, "validity_days").parse::<u32>().map(|d| d.clamp(1, 3650)).unwrap_or(default)
}

fn key_source(fields: &HashMap<String, String>) -> Result<KeySource, String> {
    match field(fields, "key").as_str() {
        "csr" => {
            let csr = field(fields, "csr");
            if csr.is_empty() {
                Err("Paste the client's CSR, or choose a key to generate.".to_string())
            } else {
                Ok(KeySource::Csr(csr))
            }
        }
        id => Ok(KeySource::Generate(KeyType::from_id(id).unwrap_or_default())),
    }
}

fn onboard_form(fields: &HashMap<String, String>, key: KeySource, validity_days: u32) -> OnboardForm {
    let ae_title = field(fields, "ae_title");
    let move_destination = checked(fields, "move_dest").then(|| {
        let mut port = field(fields, "move_port");
        if port.is_empty()
            && let Some(implied) = onboard::implied_port(&ae_title)
        {
            port = implied.to_string();
        }
        MoveDestForm {
            port,
            send_rs_url: field(fields, "move_send_rs_url"),
            max_associations: field(fields, "move_max_associations"),
            tls: checked(fields, "move_tls"),
            tls_server_name: field(fields, "move_tls_server_name"),
            tls_ca_cert: field(fields, "move_tls_ca_cert"),
        }
    });
    OnboardForm {
        ae_title,
        description: field(fields, "description"),
        validity_days,
        key,
        dimse: checked(fields, "dimse"),
        dicomweb: checked(fields, "dicomweb"),
        client_host: field(fields, "client_host"),
        san_from_host: checked(fields, "san_from_host"),
        move_destination,
        allowed_caller: checked(fields, "allowed_caller"),
        caller_ip_from_host: checked(fields, "caller_ip_from_host"),
        browser_origin: field(fields, "browser_origin"),
        enable_auth: checked(fields, "enable_auth"),
        client_auth_optional: checked(fields, "client_auth_optional"),
        gateway_host: field(fields, "gateway_host"),
    }
}

fn server_details(fields: &HashMap<String, String>) -> pki::CertDetails {
    let dns = field(fields, "san_dns");
    let ip = field(fields, "san_ip");
    let common_name = dicom_gateway::config_edit::parse_csv_items(&dns)
        .into_iter()
        .chain(dicom_gateway::config_edit::parse_csv_items(&ip))
        .next()
        .unwrap_or_default();
    let days = i64::from(validity_days(fields, 825));
    let today = chrono::Utc::now().date_naive();
    pki::CertDetails {
        common_name,
        organization: "DICOM Gateway".to_string(),
        san_dns_csv: dns,
        san_ip_csv: ip,
        valid_from_ymd: today.format("%Y-%m-%d").to_string(),
        valid_to_ymd: (today + chrono::Duration::days(days)).format("%Y-%m-%d").to_string(),
        ..Default::default()
    }
}

/// Why a bundle may not be handed out on this listener (Decision 12): it holds
/// a private key and a bearer token, which plain HTTP across a network would
/// hand to anyone on the path.
fn download_refusal(state: &AdminState) -> Option<&'static str> {
    if state.opts.scheme == "https" || state.opts.addr.ip().is_loopback() {
        None
    } else {
        Some("the admin UI is served over plain HTTP across the network, and a bundle holds a private key and a token")
    }
}

fn pki_paths(state: &AdminState) -> Result<PkiPaths, String> {
    let path = &state.opts.config_path;
    let cfg = dicom_gateway::config::parse_file(path).map_err(|e| format!("Cannot read the configuration: {e:#}"))?;
    Ok(PkiPaths::of(path, &cfg.pki))
}

fn context<'a>(state: &'a AdminState, draft: &ConfigDraft, csrf: &'a str, user: &'a str) -> ClientsContext<'a> {
    let path = &state.opts.config_path;
    let paths = pki_paths(state).ok();
    let ca = paths.as_ref().and_then(|p| GatewayCa::load(p).ok().flatten());

    let mut notices = Vec::new();
    if let Some(paths) = &paths {
        let crl = draft.frontend.tls_crl.trim();
        if !crl.is_empty() && !pki::same_file(&onboard::anchored(path, crl), &paths.crl) {
            notices.push(format!(
                "[frontend] tls_crl names {crl}, not the gateway CA's CRL: revoking a client here \
                 does not reach the listeners until it does."
            ));
        }
    }
    if draft.admin.require_client_cert
        && draft.admin.tls_client_ca.trim().is_empty()
        && draft.frontend.tls_client_ca.trim().is_empty()
    {
        notices.push(
            "The admin UI requires a client certificate but names no CA of its own: set \
             [admin] tls_client_ca, since the frontend's CA will trust the clients issued here."
                .to_string(),
        );
    }

    ClientsContext {
        title_name: state.opts.title_name(),
        identity: state.opts.identity_label(),
        csrf,
        user,
        read_only: !state.opts.allow_config_write,
        download_refusal: download_refusal(state),
        ca_subject: ca.as_ref().map(GatewayCa::subject),
        ca_path: paths.map(|p| p.dir.display().to_string()).unwrap_or_default(),
        server_cert: onboard::server_cert_summary(draft, path, ca.as_ref()),
        gateway_host: onboard::default_gateway_host(draft),
        notices,
    }
}

fn error_page(state: &AdminState, draft: &ConfigDraft, csrf: &str, user: &str, message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Html(clients_page::render(
            draft,
            &context(state, draft, csrf, user),
            Some(&Banner { kind: "error", text: message.to_string() }),
        )),
    )
        .into_response()
}

fn refuse(state: &AdminState, csrf: &str, user: &str, message: &str) -> Response {
    error_page(state, &draft_again(state), csrf, user, message)
}

fn unreadable(state: &AdminState, e: &anyhow::Error) -> Response {
    Html(format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Clients</title>\
         <p>Cannot read {}:<br><code>{}</code></p><p>Fix the file in a text editor.</p>",
        super::config_page::escape(&state.opts.config_path.display().to_string()),
        super::config_page::escape(&format!("{e:#}"))
    ))
    .into_response()
}

fn identity(state: &AdminState, session: Option<&SessionInfo>) -> (String, String) {
    match session {
        Some(session) => (session.csrf.clone(), session.user.clone()),
        None => (state.open_csrf.to_string(), String::new()),
    }
}

fn urlencode(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::auth::{LoginThrottle, Sessions};
    use super::super::server::{build_router, AdminOptions, AdminState};
    use super::super::sop_class_routes::tests::{gateway, OPEN_CSRF};

    const CONFIG: &str = r#"
[frontend]
mode = "dimse"

[frontend.scp]
ae_title = "GATEWAY"
port = 11112

[backend]
mode = "archive"

[archive]
dir = "archive"
"#;

    /// Serve the admin router for the configuration at `config`, as if bound
    /// to `bound` over plain HTTP.
    async fn serve(config: &Path, bound: &str) -> SocketAddr {
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let state = AdminState {
            gateway: gateway(),
            opts: Arc::new(AdminOptions {
                instance: "gw".to_string(),
                name: None,
                addr: bound.parse().unwrap(),
                scheme: "http",
                tls: None,
                client_auth_required: false,
                allow_control: false,
                accounts: Vec::new(),
                session_ttl: Duration::from_secs(60),
                config_path: config.to_path_buf(),
                allow_config_write: true,
                allow_token_api: false,
                browse_roots: Vec::new(),
                allow_patient_edit: false,
                log_dir: None,
                log_file: false,
                archive_browser: None,
                audit_readers: Vec::new(),
                audit_readers_only: false,
            }),
            started_unix: 0,
            stop_rx,
            sessions: Arc::new(Sessions::new(Duration::from_secs(60))),
            throttle: Arc::new(LoginThrottle::new()),
            open_csrf: Arc::new(OPEN_CSRF.to_string()),
            run: "test-run".into(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state);
        tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .unwrap();
        });
        addr
    }

    async fn post(addr: SocketAddr, fields: &[(&str, &str)]) -> (u16, String) {
        let body: String = form_urlencoded::Serializer::new(String::new()).extend_pairs(fields).finish();
        let message = format!(
            "POST /clients HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\
             Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.write_all(message.as_bytes()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let status = response.split(' ').nth(1).unwrap().parse().unwrap();
            (status, response)
        })
        .await
        .unwrap()
    }

    fn setup() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gw.toml");
        std::fs::write(&config, CONFIG).unwrap();
        (dir, config)
    }

    const CREATE: &[(&str, &str)] = &[
        ("csrf", OPEN_CSRF),
        ("action", "create"),
        ("ae_title", "RET4006"),
        ("key", "p256"),
        ("validity_days", "30"),
        ("dimse", "on"),
        ("client_host", "10.0.0.9"),
        ("move_dest", "on"),
        ("enable_auth", "on"),
    ];

    #[tokio::test(flavor = "multi_thread")]
    async fn a_post_without_the_form_token_changes_nothing() {
        let (_dir, config) = setup();
        let addr = serve(&config, "127.0.0.1:8443").await;
        let mut fields = CREATE.to_vec();
        fields[0] = ("csrf", "wrong");
        let (status, body) = post(addr, &fields).await;
        assert_eq!(status, 400);
        assert!(body.contains("no longer valid"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creating_a_client_saves_it_and_answers_with_the_bundle() {
        let (dir, config) = setup();
        let addr = serve(&config, "127.0.0.1:8443").await;
        let (status, body) = post(addr, CREATE).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#"download="RET4006-bundle.zip" href="data:application/zip;base64,"#));
        assert!(body.contains("Password of"));

        let cfg = crate::config::load(&config).expect("the saved configuration starts");
        let auth = cfg.auth.expect("auth switched on");
        assert_eq!(auth.clients[0].ae_title, "RET4006");
        assert!(auth.clients[0].cert_serial.is_some());
        assert_eq!(cfg.move_destinations[0].port, Some(4006), "port from the RET<port> convention");
        assert!(dir.path().join("pki/gw/ca.pem").exists());
        assert!(dir.path().join("pki/gw/crl.pem").exists());

        // The same AE title again is refused, and nothing changes.
        let before = std::fs::read_to_string(&config).unwrap();
        let (status, body) = post(addr, CREATE).await;
        assert_eq!(status, 400);
        assert!(body.contains("exists already"), "{body}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

        // Removing revokes the certificate and redirects to the list.
        let serial = auth.clients[0].cert_serial.clone().unwrap();
        let (status, response) = post(addr, &[("csrf", OPEN_CSRF), ("action", "remove"), ("ae_title", "RET4006")]).await;
        assert_eq!(status, 303, "{response}");
        assert!(response.contains("location: clients?saved=test-run"), "{response}");
        let cfg = crate::config::load(&config).unwrap();
        assert!(cfg.auth.unwrap().clients.is_empty());
        assert!(cfg.move_destinations.is_empty());
        let crl = std::fs::read_to_string(dir.path().join("pki/gw/crl.pem")).unwrap();
        let revoked = dicom_gateway::pki::revoked_serials(&crl).unwrap();
        assert_eq!(hex::encode(&revoked[0].0), serial);
    }

    /// A bundle holds a private key and a token: never over plain HTTP
    /// across the network (Decision 12).
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_issued_over_plain_http_on_the_network() {
        let (dir, config) = setup();
        let addr = serve(&config, "10.1.2.3:8443").await;
        let (status, body) = post(addr, CREATE).await;
        assert_eq!(status, 400);
        assert!(body.contains("Not issued: the admin UI is served over plain HTTP"), "{body}");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
        assert!(!dir.path().join("pki").exists(), "not even the CA");
    }
}
