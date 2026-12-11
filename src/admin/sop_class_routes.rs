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
//! The SOP Classes tab: classes the DIMSE backend learned and the recoveries
//! that taught it them, and classes the DIMSE frontend refused or could not
//! send back.
//!
//! Nothing here writes the configuration. Saving it restarts the instance, so
//! the tab shows UIDs ready to copy and the configuration page stays the one
//! place that restarts.

use axum::{
    extract::{Extension, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use tracing::info;

use super::auth::SessionInfo;
use super::server::{sop_class_name, AdminState, ApiError};
use crate::tui::sop_classes::{NotOffered, RefusedContext};

#[derive(Debug, Serialize)]
pub(super) struct SopClassesReport {
    /// Places the learned classes may take; absent without a DIMSE backend
    /// retrieving by C-GET.
    capacity: Option<usize>,
    /// Most recently needed first.
    learned: Vec<LearnedDto>,
    /// Newest first.
    recoveries: Vec<RecoveryDto>,
    /// Most recently seen first.
    refused: Vec<RefusedDto>,
    not_offered: Vec<NotOfferedDto>,
}

#[derive(Debug, Serialize)]
struct LearnedDto {
    uid: String,
    name: String,
    first_learned_unix: u64,
    last_needed_unix: u64,
    recoveries: u64,
    instances: u64,
}

#[derive(Debug, Serialize)]
struct ClassDto {
    uid: String,
    name: String,
}

#[derive(Debug, Serialize)]
struct RecoveryDto {
    unix_ms: u64,
    scope_uid: String,
    missing: u64,
    unproposed_classes: Vec<ClassDto>,
    recovered: u64,
    still_failed: u64,
}

#[derive(Debug, Serialize)]
struct RefusedDto {
    #[serde(flatten)]
    entry: RefusedContext,
    name: String,
}

#[derive(Debug, Serialize)]
struct NotOfferedDto {
    #[serde(flatten)]
    entry: NotOffered,
    name: String,
}

/// Everything the tab shows. Fetched by the tab while it is open.
pub(super) async fn api_sop_classes(State(state): State<AdminState>) -> Json<SopClassesReport> {
    let gateway = &state.gateway;
    let learned = gateway.learned_sop_classes.get();
    Json(SopClassesReport {
        capacity: learned.map(|l| l.capacity()),
        learned: learned
            .map(|l| l.entries())
            .unwrap_or_default()
            .into_iter()
            .map(|e| LearnedDto {
                name: sop_class_name(&e.uid),
                uid: e.uid,
                first_learned_unix: e.first_learned,
                last_needed_unix: e.last_needed,
                recoveries: e.recoveries,
                instances: e.instances,
            })
            .collect(),
        recoveries: learned
            .map(|l| l.recoveries())
            .unwrap_or_default()
            .into_iter()
            .map(|r| RecoveryDto {
                unix_ms: r.unix_ms,
                scope_uid: r.scope_uid,
                missing: r.missing,
                unproposed_classes: r
                    .unproposed_classes
                    .into_iter()
                    .map(|uid| ClassDto { name: sop_class_name(&uid), uid })
                    .collect(),
                recovered: r.recovered,
                still_failed: r.still_failed,
            })
            .collect(),
        refused: gateway
            .sop_classes
            .refused()
            .into_iter()
            .map(|entry| RefusedDto { name: sop_class_name(&entry.sop_class_uid), entry })
            .collect(),
        not_offered: gateway
            .sop_classes
            .not_offered()
            .into_iter()
            .map(|entry| NotOfferedDto { name: sop_class_name(&entry.sop_class_uid), entry })
            .collect(),
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct ForgetRequest {
    uid: String,
}

/// Remove a learned class from memory and file. The next retrieve that needs
/// it recovers it again and learns it back.
///
/// CSRF-checked by `require_session` like every other POST. Not gated on
/// `allow_control`, like the performance reset: it discards what the gateway
/// learned, never data.
pub(super) async fn api_forget(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Json(request): Json<ForgetRequest>,
) -> Result<StatusCode, ApiError> {
    let learned = state.gateway.learned_sop_classes.get().cloned().ok_or_else(|| {
        ApiError::new(StatusCode::NOT_FOUND, "this instance learns no SOP classes")
    })?;
    let uid = request.uid.trim().to_string();
    let forget_uid = uid.clone();
    let forgotten = tokio::task::spawn_blocking(move || learned.forget(&forget_uid))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !forgotten {
        return Err(ApiError::new(StatusCode::NOT_FOUND, format!("{uid} is not a learned SOP class")));
    }
    let who = session
        .map(|Extension(s)| s.user)
        .unwrap_or_else(|| "(no login configured)".to_string());
    info!(user = %who, sop_class = %uid, "Learned SOP class forgotten from the admin UI");
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
pub(super) mod tests {
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::auth::{Account, LoginThrottle, Sessions};
    use super::super::server::{build_router, AdminOptions, AdminState};
    use crate::backend::LearnedClasses;
    use crate::tui::state::{GatewayConfig, GatewayState};

    const PRIVATE: &str = "1.2.826.0.1.3680043.2.1234.5.1";
    const CT: &str = "1.2.840.10008.5.1.4.1.1.2";
    pub(in crate::admin) const OPEN_CSRF: &str = "open-csrf-token";

    pub(in crate::admin) fn gateway() -> Arc<GatewayState> {
        GatewayState::new(GatewayConfig {
            config_name: "test".to_string(),
            dimse_scp: Some("GW@localhost:11112".to_string()),
            dicomweb_frontend: None,
            dicomweb_frontend_path: None,
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: None,
            auth_enabled: false,
            sop_classes_learned: true,
            sop_classes_negotiation: true,
        })
    }

    /// Serve the admin router on loopback; returns its address.
    pub(in crate::admin) async fn serve(gateway: Arc<GatewayState>, accounts: Vec<Account>) -> SocketAddr {
        serve_with(gateway, accounts, false).await
    }

    /// [`serve`], choosing `[archive] allow_patient_edit`.
    pub(in crate::admin) async fn serve_with(
        gateway: Arc<GatewayState>,
        accounts: Vec<Account>,
        allow_patient_edit: bool,
    ) -> SocketAddr {
        serve_opts(gateway, accounts, allow_patient_edit, None, false, None).await
    }

    /// [`serve`], choosing `[admin] allow_token_api`.
    pub(in crate::admin) async fn serve_token_api(
        gateway: Arc<GatewayState>,
        accounts: Vec<Account>,
        allow_token_api: bool,
    ) -> SocketAddr {
        serve_opts(gateway, accounts, false, None, allow_token_api, None).await
    }

    /// [`serve`], with the Log tab's file viewer reading `log_dir`.
    pub(in crate::admin) async fn serve_with_log_dir(
        gateway: Arc<GatewayState>,
        accounts: Vec<Account>,
        log_dir: Option<std::path::PathBuf>,
    ) -> SocketAddr {
        serve_opts(gateway, accounts, false, log_dir, false, None).await
    }

    /// [`serve`] for the audit log: `Some` names the accounts with
    /// `audit_reader = true` under `[atna] enforce`; `None` is without it.
    pub(in crate::admin) async fn serve_audit(
        gateway: Arc<GatewayState>,
        accounts: Vec<Account>,
        audit_readers: Option<Vec<String>>,
    ) -> SocketAddr {
        serve_opts(gateway, accounts, false, None, false, audit_readers).await
    }

    async fn serve_opts(
        gateway: Arc<GatewayState>,
        accounts: Vec<Account>,
        allow_patient_edit: bool,
        log_dir: Option<std::path::PathBuf>,
        allow_token_api: bool,
        audit_readers: Option<Vec<String>>,
    ) -> SocketAddr {
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let state = AdminState {
            gateway,
            opts: Arc::new(AdminOptions {
                instance: "test".to_string(),
                name: None,
                addr: "127.0.0.1:0".parse().unwrap(),
                scheme: "http",
                tls: None,
                client_auth_required: false,
                allow_control: false,
                accounts,
                session_ttl: Duration::from_secs(60),
                config_path: "config.toml".into(),
                allow_config_write: false,
                allow_token_api,
                browse_roots: Vec::new(),
                allow_patient_edit,
                log_file: log_dir.is_some(),
                log_dir,
                archive_browser: None,
                audit_readers_only: audit_readers.is_some(),
                audit_readers: audit_readers.unwrap_or_default(),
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

    /// One HTTP/1.1 request; returns the status and body.
    pub(in crate::admin) async fn request(addr: SocketAddr, method: &str, path: &str, csrf: Option<&str>, body: &str) -> (u16, String) {
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(token) = csrf {
            head.push_str(&format!("X-CSRF-Token: {token}\r\n"));
        }
        let message = format!("{head}\r\n{body}");
        tokio::task::spawn_blocking(move || {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.write_all(message.as_bytes()).unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            let status = response.split(' ').nth(1).unwrap().parse().unwrap();
            let body = response.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
            (status, body)
        })
        .await
        .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_report_lists_learned_refused_and_not_offered_classes() {
        let gateway = gateway();
        let learned = Arc::new(LearnedClasses::in_memory("PACS@host:104", 38));
        learned.learn(PRIVATE, 2);
        gateway.set_learned_sop_classes(learned);
        gateway.sop_classes.record_refused(
            "MODALITY", "10.0.0.5", PRIVATE,
            crate::tui::sop_classes::RefusalReason::AbstractSyntaxNotSupported,
        );
        gateway.sop_classes.record_not_offered("ARCHIVE2", CT);
        let addr = serve(gateway, Vec::new()).await;

        let (status, body) = request(addr, "GET", "/api/sop-classes", None, "").await;
        assert_eq!(status, 200, "{body}");
        let report: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(report["capacity"], 38);
        assert_eq!(report["learned"][0]["uid"], PRIVATE);
        assert_eq!(report["learned"][0]["instances"], 2);
        assert_eq!(report["refused"][0]["peer_aet"], "MODALITY");
        assert_eq!(report["refused"][0]["sop_class_uid"], PRIVATE);
        assert_eq!(report["refused"][0]["reason"], "abstract_syntax_not_supported");
        assert_eq!(report["not_offered"][0]["peer_aet"], "ARCHIVE2");
        assert_eq!(report["not_offered"][0]["name"], "CT Image Storage");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_needs_the_csrf_token() {
        let gateway = gateway();
        let learned = Arc::new(LearnedClasses::in_memory("PACS@host:104", 38));
        learned.learn(PRIVATE, 1);
        gateway.set_learned_sop_classes(Arc::clone(&learned));
        let addr = serve(gateway, Vec::new()).await;
        let body = format!(r#"{{"uid":"{PRIVATE}"}}"#);

        let (status, _) = request(addr, "POST", "/api/sop-classes/forget", None, &body).await;
        assert_eq!(status, 403);
        assert_eq!(learned.classes(), [PRIVATE], "a refused request forgets nothing");

        let (status, _) = request(addr, "POST", "/api/sop-classes/forget", Some(OPEN_CSRF), &body).await;
        assert_eq!(status, 204);
        assert!(learned.classes().is_empty());

        let (status, _) = request(addr, "POST", "/api/sop-classes/forget", Some(OPEN_CSRF), &body).await;
        assert_eq!(status, 404, "already forgotten");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn forget_needs_a_session_when_logins_are_configured() {
        let gateway = gateway();
        let learned = Arc::new(LearnedClasses::in_memory("PACS@host:104", 38));
        learned.learn(PRIVATE, 1);
        gateway.set_learned_sop_classes(Arc::clone(&learned));
        let accounts = vec![Account { name: "op".to_string(), hash: "unused".to_string() }];
        let addr = serve(gateway, accounts).await;

        let body = format!(r#"{{"uid":"{PRIVATE}"}}"#);
        let (status, _) = request(addr, "POST", "/api/sop-classes/forget", Some(OPEN_CSRF), &body).await;
        assert_eq!(status, 401);
        assert_eq!(learned.classes(), [PRIVATE]);
    }
}
