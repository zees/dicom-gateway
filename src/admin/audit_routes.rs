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
//! The Audit page (plan 44 A5): search the audit repository, read one
//! record, verify the hash chain.
//!
//! Under `[atna] enforce` only a logged-in account with `audit_reader = true`
//! gets anything but the page shell: the log names patients and who looked
//! at them, and without accounts nothing would say who did. Otherwise
//! whoever may use the admin UI may read it — this is a test archive. Every
//! search and every record read is itself recorded (Audit Log Used).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, Extension, Path, Query, RawQuery, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse},
    Json,
};
use serde::Deserialize;

use super::auth::SessionInfo;
use super::server::{attr_escape, AdminState, ApiError};
use crate::audit::context::AuditContext;
use crate::audit::repo::{AuditLog, Filter};
use crate::audit::Actor;

/// Records one search returns.
const PAGE: usize = 100;
/// The reader recorded in Audit Log Used when the admin UI has no login.
const ANONYMOUS: &str = "admin UI without login";

pub async fn get_audit_page(State(state): State<AdminState>, session: Option<Extension<SessionInfo>>) -> Html<String> {
    let (csrf, user) = match session.as_deref() {
        Some(s) => (s.csrf.clone(), s.user.clone()),
        None => (state.open_csrf.to_string(), String::new()),
    };
    let opts = &state.opts;
    Html(
        include_str!("assets/audit.html")
            .replace("{{csrf}}", &attr_escape(&csrf))
            .replace("{{user}}", &attr_escape(&user))
            .replace("{{name}}", &attr_escape(opts.title_name()))
            .replace("{{identity}}", &attr_escape(&opts.identity_label())),
    )
}

pub async fn audit_js() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8")], include_str!("assets/audit.js"))
}

/// The audit context and repository, for a session allowed to read them.
fn reader(
    state: &AdminState,
    session: Option<&SessionInfo>,
    peer: SocketAddr,
) -> Result<(Arc<AuditContext>, Arc<AuditLog>, Actor), ApiError> {
    let not_here = || ApiError::new(StatusCode::NOT_FOUND, "this instance keeps no audit repository: [atna.repository]");
    let ctx = state.gateway.audit().cloned().ok_or_else(not_here)?;
    let log = ctx.log().cloned().ok_or_else(not_here)?;
    if !state.opts.audit_readers_only {
        // Whoever got past the admin UI's own login, or reached it on
        // loopback without one; recorded by name when there is one.
        let user = session.map(|s| s.user.as_str()).filter(|u| !u.is_empty()).unwrap_or(ANONYMOUS);
        return Ok((ctx, log, Actor::person(user, Some(peer.ip().to_string()))));
    }
    let Some(user) = session.map(|s| s.user.as_str()) else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "with [atna] enforce, the audit log can only be read after logging in with an account \
             that has audit_reader = true",
        ));
    };
    if !state.opts.audit_readers.iter().any(|r| r == user) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, format!("{user} may not read the audit log (audit_reader)")));
    }
    Ok((ctx, log, Actor::person(user, Some(peer.ip().to_string()))))
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// The search form, as the page sends it: empty fields are left out.
#[derive(Debug, Default, Deserialize)]
pub struct SearchQuery {
    from: Option<i64>,
    to: Option<i64>,
    event: Option<String>,
    outcome: Option<i64>,
    user: Option<String>,
    patient: Option<String>,
    study: Option<String>,
    source: Option<String>,
    origin: Option<String>,
    parse_error: Option<bool>,
    before: Option<i64>,
}

impl SearchQuery {
    fn filter(self) -> Filter {
        let text = |v: Option<String>| v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Filter {
            from: self.from,
            to: self.to,
            event_id: text(self.event),
            outcome: self.outcome,
            user: text(self.user),
            patient: text(self.patient),
            study: text(self.study),
            source_id: text(self.source),
            origin: text(self.origin),
            parse_error: self.parse_error,
        }
    }
}

/// `GET /api/audit/records`: newest first, [`PAGE`] at a time; `next` is
/// the `before` for the following page.
pub async fn api_records(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    RawQuery(raw): RawQuery,
    Query(query): Query<SearchQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ctx, log, user) = reader(&state, session.as_deref(), peer)?;
    let before = query.before;
    let filter = query.filter();
    let records = tokio::task::spawn_blocking(move || log.repo.search(&filter, before, PAGE))
        .await
        .map_err(internal)?
        .map_err(|e| internal(format!("{e:#}")))?;
    ctx.log_used(user, format!("audit:search?{}", raw.unwrap_or_default()));
    let next = (records.len() == PAGE).then(|| records.last().map(|r| r.seq)).flatten();
    Ok(Json(serde_json::json!({ "records": records, "next": next })))
}

/// `GET /api/audit/records/{seq}`: one record with its participants, objects
/// and the message as received.
pub async fn api_record(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(seq): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ctx, log, user) = reader(&state, session.as_deref(), peer)?;
    let record = tokio::task::spawn_blocking(move || log.repo.get(seq))
        .await
        .map_err(internal)?
        .map_err(|e| internal(format!("{e:#}")))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, format!("record {seq} does not exist")))?;
    ctx.log_used(user, format!("audit:record/{seq}"));
    Ok(Json(serde_json::json!({
        "summary": record.summary,
        "origin_subject": record.origin_subject,
        "event_types": record.event_types,
        "site_id": record.site_id,
        "truncated": record.truncated,
        "participants": record.participants,
        "objects": record.objects,
        "raw": String::from_utf8_lossy(&record.raw),
        "hash": record.hash,
    })))
}

/// `GET /api/audit/verify`: the last chain check, if any, the state of
/// forwarding to a remote ARR, and what the receiver has had from whom.
pub async fn api_last_check(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ctx, log, _) = reader(&state, session.as_deref(), peer)?;
    Ok(Json(serde_json::json!({
        "check": log.last_check(),
        "forwarding": ctx.forwarder().map(|f| f.report()),
        "receiving": ctx.receiver().map(|r| r.report()),
    })))
}

/// `POST /api/audit/verify`: check the whole chain now. A break is reported
/// like one found at startup.
pub async fn api_verify(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ctx, log, user) = reader(&state, session.as_deref(), peer)?;
    let checking = Arc::clone(&log);
    let check = tokio::task::spawn_blocking(move || checking.verify(true))
        .await
        .map_err(internal)?
        .map_err(|e| internal(format!("{e:#}")))?;
    log.report(&check, &ctx.sink, &ctx.gateway);
    ctx.log_used(user, "audit:verify".to_string());
    Ok(Json(serde_json::json!({ "check": check })))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::auth::{hash_password, Account};
    use super::super::sop_class_routes::tests::{gateway, serve_audit};
    use crate::audit::context::AuditContext;
    use crate::audit::repo::{AuditLog, AuditRepo, Incoming};
    use crate::audit::{Actor, AuditSink, EventKind};

    /// A gateway whose audit context reads a repository holding two records.
    fn audited() -> (tempfile::TempDir, Arc<crate::tui::GatewayState>, tokio::sync::mpsc::Receiver<crate::audit::AuditEvent>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.db");
        let repo = Arc::new(AuditRepo::open(&path, 65536).unwrap());
        repo.insert(vec![
            Incoming::local(b"<13>1 - h a - X - first".to_vec()),
            Incoming::local(b"<13>1 - h a - X - second".to_vec()),
        ])
        .unwrap();
        let (sink, rx) = AuditSink::channel(16);
        let ctx = AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None)).with_log(Arc::new(AuditLog::new(repo, path)));
        let gateway = gateway();
        gateway.set_audit(Arc::new(ctx));
        (dir, gateway, rx)
    }

    /// Log in as `user` (password `pw`); the session cookie.
    async fn login(client: &reqwest::Client, addr: std::net::SocketAddr, user: &str) -> String {
        let resp = client
            .post(format!("http://{addr}/login"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("username={user}&password=pw"))
            .send()
            .await
            .unwrap();
        let cookie = resp.headers().get("set-cookie").expect("a session cookie").to_str().unwrap();
        cookie.split(';').next().unwrap().to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn under_enforce_only_an_audit_reader_reads_the_log_and_reading_is_recorded() {
        let (_dir, gateway, mut rx) = audited();
        let accounts = ["reader", "other"].map(|name| Account { name: name.into(), hash: hash_password("pw").unwrap() }).to_vec();
        let addr = serve_audit(gateway, accounts, Some(vec!["reader".into()])).await;
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let get = |cookie: Option<String>, path: &'static str| {
            let mut req = client.get(format!("http://{addr}{path}"));
            if let Some(cookie) = cookie {
                req = req.header("Cookie", cookie);
            }
            async move { req.send().await.unwrap() }
        };

        assert_eq!(get(None, "/api/audit/records").await.status().as_u16(), 401, "no session");
        let other = login(&client, addr, "other").await;
        assert_eq!(get(Some(other), "/api/audit/records").await.status().as_u16(), 403, "not an audit reader");
        while rx.try_recv().is_ok() {} // the logins

        let reader = login(&client, addr, "reader").await;
        let resp = get(Some(reader.clone()), "/api/audit/records").await;
        assert_eq!(resp.status().as_u16(), 200);
        let body: serde_json::Value = resp.json().await.unwrap();
        let seqs: Vec<i64> = body["records"].as_array().unwrap().iter().map(|r| r["seq"].as_i64().unwrap()).collect();
        assert_eq!(seqs, [2, 1], "newest first");

        let record: serde_json::Value = get(Some(reader), "/api/audit/records/1").await.json().await.unwrap();
        assert!(record["raw"].as_str().unwrap().ends_with("first"));

        let used: Vec<(String, String)> = std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e.kind {
                EventKind::AuditLogUsed { user, log_uri, .. } => Some((user.user_id, log_uri)),
                _ => None,
            })
            .collect();
        assert_eq!(used, [("reader".to_string(), "audit:search?".to_string()), ("reader".to_string(), "audit:record/1".to_string())]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn under_enforce_without_logins_nobody_reads_the_log() {
        let (_dir, gateway, _rx) = audited();
        let addr = serve_audit(gateway, Vec::new(), Some(Vec::new())).await;
        let status = reqwest::get(format!("http://{addr}/api/audit/records")).await.unwrap().status();
        assert_eq!(status.as_u16(), 403);
    }

    /// Without `[atna] enforce`, the admin UI's own access rules decide: any
    /// account, or anyone on a UI without accounts. Reading is still recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn without_enforce_whoever_uses_the_admin_ui_reads_the_log() {
        let (_dir, gateway, mut rx) = audited();
        let addr = serve_audit(gateway, Vec::new(), None).await;
        let status = reqwest::get(format!("http://{addr}/api/audit/records")).await.unwrap().status();
        assert_eq!(status.as_u16(), 200);
        let used = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|e| match e.kind {
            EventKind::AuditLogUsed { user, .. } => Some(user.user_id),
            _ => None,
        });
        assert_eq!(used.as_deref(), Some(super::ANONYMOUS));

        let (_dir, gateway, _rx) = audited();
        let accounts = vec![Account { name: "other".into(), hash: hash_password("pw").unwrap() }];
        let addr = serve_audit(gateway, accounts, None).await;
        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        assert_eq!(client.get(format!("http://{addr}/api/audit/records")).send().await.unwrap().status().as_u16(), 401, "still a login");
        let cookie = login(&client, addr, "other").await;
        let resp = client.get(format!("http://{addr}/api/audit/records")).header("Cookie", cookie).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "no audit_reader needed");
    }
}
