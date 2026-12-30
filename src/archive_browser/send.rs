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
//! Sending from the archive browser: push studies, series or instances to a
//! target typed into the page.
//!
//! A target is either `AET@host:port`, delivered by C-STORE, or an
//! `http(s)://` DICOMweb service root, delivered by STOW-RS. Both go through
//! the retrieve → deliver pipeline C-MOVE and SEND-RS already use.
//!
//! **The target is free text.** Whoever can open the page can make the gateway
//! send patient data to any address it can reach. That is acceptable only
//! while the browser is a loopback test feature; before it is exposed, sending
//! needs a login or a restriction to configured destinations.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

use anyhow::{anyhow, bail, Result};
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::{
    backend::{Backend, InstanceId, SendResult},
    config::{Config, DimseClientConfig, RetrieveMethod},
    dicomweb::client::stow::StowClient,
    perf::OpMeter,
    push::{execute_push, PushDelivery},
    tui::GatewayState,
};

use super::BrowserState;

/// Most scopes one send may name: a patient with this many studies is a
/// mistake in the page, not a send.
const MAX_ITEMS: usize = 1000;

/// Finished jobs kept for the page to read back.
const KEPT_JOBS: usize = 100;

// ── Target ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// C-STORE to `aet` at `host:port`.
    Dimse { aet: String, host: String, port: u16 },
    /// STOW-RS to `base_url` (the client appends `/studies`).
    Stow { base_url: String },
}

/// The transfer records of one sent entry (plan 43): from the archive to
/// `target`, asked for by the archive browser.
fn audit_send(state: &BrowserState, target: &Target) -> Option<crate::audit::context::TransferAudit> {
    let audit = state.gateway.audit()?;
    let to = match target {
        Target::Dimse { aet, host, .. } => crate::audit::Actor::dicom_node(aet, Some(host.clone()), None),
        Target::Stow { base_url } => crate::audit::context::url_node(base_url),
    };
    Some(crate::audit::context::Parties::new(audit, super::browser_actor(), None, None).outbound(Some(to)))
}

impl Target {
    fn protocol(&self) -> &'static str {
        match self {
            Target::Dimse { .. } => "C-STORE",
            Target::Stow { .. } => "STOW-RS",
        }
    }
}

/// Parse `AET@host:port` or an `http(s)://` URL.
pub(super) fn parse_target(text: &str) -> Result<Target> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();

    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = reqwest::Url::parse(text).map_err(|e| anyhow!("not a URL: {e}"))?;
        if url.host_str().is_none_or(str::is_empty) {
            bail!("the URL has no host");
        }
        // The service root is wanted; `…/studies` is what a user copies from
        // a STOW-RS example, and the client appends it itself.
        let mut base = url.as_str().trim_end_matches('/').to_string();
        if let Some(root) = base.strip_suffix("/studies") {
            base = root.to_string();
        }
        return Ok(Target::Stow { base_url: base });
    }

    let (aet, address) = text
        .split_once('@')
        .ok_or_else(|| anyhow!("expected AET@host:port or an http(s):// URL"))?;
    let aet = aet.trim();
    if aet.is_empty() || aet.len() > 16 {
        bail!("the AE title must be 1 to 16 characters");
    }
    if aet.contains('\\') || aet.chars().any(char::is_control) {
        bail!("the AE title contains a character DICOM does not allow");
    }
    let (host, port) = address
        .trim()
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("expected AET@host:port — the port is missing"))?;
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        bail!("the host is missing");
    }
    let port: u16 = port
        .trim()
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| anyhow!("{port:?} is not a port number"))?;

    Ok(Target::Dimse { aet: aet.to_string(), host: host.to_string(), port })
}

/// What the gateway presents itself as when it is the one calling.
#[derive(Debug, Clone)]
pub(super) struct SendSettings {
    calling_aet: String,
    associations: usize,
    extra_sop_classes: Vec<String>,
}

impl SendSettings {
    pub(super) fn from_config(config: &Config) -> Self {
        Self {
            calling_aet: config.frontend.scp.ae_title.clone(),
            associations: config.frontend.scp.cmove_associations.max(1),
            extra_sop_classes: config
                .dimse_client
                .as_ref()
                .map(|dc| dc.extra_sop_classes.clone())
                .unwrap_or_default(),
        }
    }
}

fn delivery(target: &Target, settings: &SendSettings, gateway: &Arc<GatewayState>) -> Result<PushDelivery> {
    Ok(match target {
        Target::Stow { base_url } => PushDelivery::StowRs {
            client: StowClient::new_with_base_url(base_url)?,
        },
        Target::Dimse { aet, host, port } => PushDelivery::DimseCStore {
            cfg: DimseClientConfig {
                host: host.clone(),
                port: *port,
                calling_ae_title: settings.calling_aet.clone(),
                called_ae_title: aet.clone(),
                max_connections: 1,
                acquire_timeout_secs: 300,
                max_pdu_length: 262_144,
                parallel_retrieve_threshold: 0,
                retrieve_associations: 4,
                idle_association_secs: 0,
                // A typed target carries no TLS material.
                use_tls: Some(false),
                tls_server_name: None,
                tls_ca_cert: None,
                tls_client_cert: None,
                tls_client_key: None,
                auth_token: None,
                retrieve_method: RetrieveMethod::CGet,
                move_aet: None,
                move_port: None,
                extra_sop_classes: settings.extra_sop_classes.clone(),
                disabled_services: Vec::new(),
                cache: crate::config::RetrieveCacheConfig::off(),
            },
            gateway: Arc::clone(gateway),
            move_originator: None,
            dest_aet: aet.clone(),
            dest_addr: if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") },
            associations: settings.associations,
        },
    })
}

// ── Scope ─────────────────────────────────────────────────────────────────────

/// One selected entry: a study, a series in it, or an instance in that.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct ScopeItem {
    study: String,
    #[serde(default)]
    series: Option<String>,
    #[serde(default)]
    instance: Option<String>,
}

impl ScopeItem {
    /// The query level and the identifier `execute_push` takes a scope from.
    fn scope(&self) -> Result<(&'static str, InMemDicomObject)> {
        fn uid(v: &Option<String>) -> Option<&str> {
            v.as_deref().map(str::trim).filter(|s| !s.is_empty())
        }
        let study = self.study.trim();
        if study.is_empty() {
            bail!("a selected entry has no StudyInstanceUID");
        }
        let mut obj = InMemDicomObject::new_empty();
        put_uid(&mut obj, Tag(0x0020, 0x000D), study);
        let level = match (uid(&self.series), uid(&self.instance)) {
            (None, None) => "STUDY",
            (Some(series), None) => {
                put_uid(&mut obj, Tag(0x0020, 0x000E), series);
                "SERIES"
            }
            (Some(series), Some(sop)) => {
                put_uid(&mut obj, Tag(0x0020, 0x000E), series);
                put_uid(&mut obj, Tag(0x0008, 0x0018), sop);
                "IMAGE"
            }
            (None, Some(_)) => bail!("an instance was selected without its series"),
        };
        Ok((level, obj))
    }

    /// The same scope as the backend's retrieve and delete take it.
    pub(super) fn instance_id(&self) -> Result<InstanceId> {
        let (level, _) = self.scope()?;
        let text = |v: &Option<String>| v.as_deref().unwrap_or_default().trim().to_string();
        let study_uid = self.study.trim().to_string();
        Ok(match level {
            "IMAGE" => InstanceId::Instance {
                study_uid,
                series_uid: text(&self.series),
                sop_uid: text(&self.instance),
            },
            "SERIES" => InstanceId::Series { study_uid, series_uid: text(&self.series) },
            _ => InstanceId::Study { study_uid },
        })
    }

    pub(super) fn describe(&self) -> String {
        match (&self.series, &self.instance) {
            (_, Some(sop)) => format!("instance {sop}"),
            (Some(series), None) => format!("series {series}"),
            _ => format!("study {}", self.study),
        }
    }
}

fn put_uid(obj: &mut InMemDicomObject, tag: Tag, uid: &str) {
    obj.put(DataElement::new(tag, VR::UI, PrimitiveValue::from(uid)));
}

// ── Jobs ──────────────────────────────────────────────────────────────────────

/// One send, as the page polls it.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Job {
    id: u64,
    target: String,
    protocol: &'static str,
    /// `running`, then `success`, `warning` or `failure`.
    state: &'static str,
    completed: u32,
    failed: u32,
    warning: u32,
    /// Selected entries the archive no longer holds: removed after the search.
    not_found: Vec<String>,
    /// Why the send could not start or stopped, when it is not a count.
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct Jobs {
    next: AtomicU64,
    jobs: Mutex<VecDeque<Job>>,
}

impl Jobs {
    fn start(&self, target: &str, protocol: &'static str) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        // Only finished jobs are dropped: a running one is still being polled.
        while jobs.len() >= KEPT_JOBS {
            match jobs.iter().position(|j| j.state != "running") {
                Some(i) => { jobs.remove(i); }
                None => break,
            }
        }
        jobs.push_back(Job {
            id,
            target: target.to_string(),
            protocol,
            state: "running",
            completed: 0,
            failed: 0,
            warning: 0,
            not_found: Vec::new(),
            error: None,
        });
        id
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Job)) {
        let mut jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = jobs.iter_mut().find(|j| j.id == id) {
            f(job);
        }
    }

    fn get(&self, id: u64) -> Option<Job> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        jobs.iter().find(|j| j.id == id).cloned()
    }
}

// ── Routes ────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(super) struct SendRequest {
    target: String,
    items: Vec<ScopeItem>,
}

fn bad_request(message: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// `POST /api/send` — start a send; answers `202` with the job id.
pub(super) async fn post_send(
    State(state): State<BrowserState>,
    headers: HeaderMap,
    Json(req): Json<SendRequest>,
) -> Response {
    if !super::same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "foreign origin").into_response();
    }

    let target = match parse_target(&req.target) {
        Ok(t) => t,
        Err(e) => return bad_request(format!("{:?}: {e}", req.target.trim())),
    };
    if req.items.is_empty() {
        return bad_request("nothing selected to send");
    }
    if req.items.len() > MAX_ITEMS {
        return bad_request(format!("at most {MAX_ITEMS} entries can be sent at once"));
    }
    let mut scopes = Vec::with_capacity(req.items.len());
    for item in &req.items {
        match item.scope() {
            Ok(scope) => scopes.push((item.clone(), scope)),
            Err(e) => return bad_request(e.to_string()),
        }
    }
    let Some(backend) = state.backend() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "the archive is not open yet").into_response();
    };

    let id = state.jobs.start(req.target.trim(), target.protocol());
    info!(
        job = id,
        target = %req.target.trim(),
        protocol = target.protocol(),
        entries = scopes.len(),
        "Archive browser: send started"
    );
    // The browser is told 202, so a stop waits for the send.
    let job = state.gateway.shutdown.jobs.begin(format!("archive browser send {id}"));
    tokio::spawn(async move {
        run(state, backend, id, target, scopes).await;
        drop(job);
    });

    (StatusCode::ACCEPTED, Json(serde_json::json!({ "id": id }))).into_response()
}

/// `GET /api/send/{id}` — a job's counters.
pub(super) async fn get_send(State(state): State<BrowserState>, Path(id): Path<u64>) -> Response {
    match state.jobs.get(id) {
        Some(job) => Json(job).into_response(),
        None => (StatusCode::NOT_FOUND, Json(serde_json::json!({ "error": "no such send" }))).into_response(),
    }
}

/// Push every scope in turn, one `execute_push` each: a scope that delivers
/// nothing at all is then known to be gone, rather than lost in a total.
async fn run(
    state: BrowserState,
    backend: Backend,
    id: u64,
    target: Target,
    scopes: Vec<(ScopeItem, (&'static str, InMemDicomObject))>,
) {
    let jobs = Arc::clone(&state.jobs);
    let mut done = SendResult::default();

    for (item, (level, identifier)) in scopes {
        let delivery = match delivery(&target, &state.send, &state.gateway) {
            Ok(d) => d,
            Err(e) => {
                warn!(job = id, error = %format!("{e:#}"), "Archive browser: send could not start");
                jobs.update(id, |job| {
                    job.state = "failure";
                    job.error = Some(format!("{e:#}"));
                });
                return;
            }
        };

        let base = done.clone();
        let result = execute_push(
            &backend,
            std::slice::from_ref(&identifier),
            level,
            delivery,
            None,
            &OpMeter::start(),
            audit_send(&state, &target),
            |progress| {
                jobs.update(id, |job| {
                    job.completed = u32::from(base.completed) + u32::from(progress.completed);
                    job.failed = u32::from(base.failed) + u32::from(progress.failed);
                    job.warning = u32::from(base.warning) + u32::from(progress.warning);
                });
            },
        )
        .await;

        let delivered = result.completed + result.failed + result.warning;
        if delivered == 0 {
            jobs.update(id, |job| job.not_found.push(item.describe()));
        }
        done.completed = done.completed.saturating_add(result.completed);
        done.failed = done.failed.saturating_add(result.failed);
        done.warning = done.warning.saturating_add(result.warning);
        jobs.update(id, |job| {
            job.completed = u32::from(done.completed);
            job.failed = u32::from(done.failed);
            job.warning = u32::from(done.warning);
        });
    }

    jobs.update(id, |job| {
        job.state = if job.completed == 0 {
            "failure"
        } else if job.failed > 0 || job.warning > 0 || !job.not_found.is_empty() {
            "warning"
        } else {
            "success"
        };
        info!(
            job = id,
            outcome = job.state,
            completed = job.completed,
            failed = job.failed,
            warning = job.warning,
            not_found = job.not_found.len(),
            "Archive browser: send finished"
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dimse_target_parses() {
        assert_eq!(
            parse_target(" PACS@10.0.0.5:104 ").unwrap(),
            Target::Dimse { aet: "PACS".into(), host: "10.0.0.5".into(), port: 104 }
        );
        assert_eq!(
            parse_target("STORE_SCP@[::1]:11112").unwrap(),
            Target::Dimse { aet: "STORE_SCP".into(), host: "::1".into(), port: 11112 }
        );
    }

    #[test]
    fn a_dicomweb_target_is_its_service_root() {
        assert_eq!(
            parse_target("http://pacs:8080/dicomweb/").unwrap(),
            Target::Stow { base_url: "http://pacs:8080/dicomweb".into() }
        );
        assert_eq!(
            parse_target("https://pacs/dicom-web/studies").unwrap(),
            Target::Stow { base_url: "https://pacs/dicom-web".into() }
        );
    }

    #[test]
    fn malformed_targets_are_refused_with_a_reason() {
        for bad in ["", "PACS", "PACS@host", "@host:104", "PACS@:104", "PACS@host:0",
                    "PACS@host:99999", "A_VERY_LONG_AE_TITLE@host:104", "http://"] {
            assert!(parse_target(bad).is_err(), "{bad:?} was accepted");
        }
    }

    #[test]
    fn a_scope_takes_its_level_from_the_uids_given() {
        let item = |series: Option<&str>, instance: Option<&str>| ScopeItem {
            study: "1.2".into(),
            series: series.map(Into::into),
            instance: instance.map(Into::into),
        };
        assert_eq!(item(None, None).scope().unwrap().0, "STUDY");
        assert_eq!(item(Some("1.2.3"), None).scope().unwrap().0, "SERIES");
        assert_eq!(item(Some("1.2.3"), Some("1.2.3.4")).scope().unwrap().0, "IMAGE");
        assert!(item(None, Some("1.2.3.4")).scope().is_err());
    }
}
