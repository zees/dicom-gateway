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
//! The running audit pipeline: sink → writer task → destinations.
//!
//! The only destination so far is the local repository (plan 44 A3); plan 43
//! step 4 adds the syslog sender next to it. Each event is encoded once, as
//! the RFC 5424 message a remote ARR would receive, and that message is what
//! the repository stores.
//!
//! The writer takes whatever is queued, up to [`MAX_BATCH`], and stores it in
//! one transaction. Under load events pile up while a batch is written, so
//! batches grow by themselves; an idle gateway writes each event at once.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use super::encode::{SourceIdentity, SyslogHeader, syslog_message, to_xml};
use super::event::{Actor, AlertKind, AlertSubject, AppAction, AuditEvent, AuditSink, EventKind, Outcome};
use super::repo::maintenance::maintain;
use super::repo::{AuditLog, AuditRepo, Incoming};
use crate::config::Config;

/// Events queued before [`AuditSink::emit`] starts dropping.
const QUEUE: usize = 4096;
const MAX_BATCH: usize = 500;
/// How long shutdown waits for the queue to be written.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const APP_NAME: &str = "dicom-gateway";

/// How every message is labelled: fixed for the life of the process.
#[derive(Debug, Clone)]
pub struct Identity {
    pub source: SourceIdentity,
    pub header: SyslogHeader,
    /// The gateway process as an audit participant.
    pub application: Actor,
}

impl Identity {
    pub fn from_config(config: &Config) -> Self {
        let host = hostname();
        let audit_source_id = config
            .atna
            .audit_source_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| config.display_name())
            .unwrap_or_else(|| host.clone());
        let pid = std::process::id().to_string();
        let ae_title = config.frontend.scp.ae_title.trim();
        Identity {
            source: SourceIdentity {
                audit_source_id,
                enterprise_site_id: config.atna.enterprise_site_id.clone().filter(|s| !s.trim().is_empty()),
            },
            header: SyslogHeader { hostname: host, app_name: APP_NAME.into(), proc_id: pid.clone() },
            application: Actor {
                user_id: pid,
                ae_title: (!ae_title.is_empty()).then(|| ae_title.to_string()),
                user_name: Some(APP_NAME.into()),
                address: None,
            },
        }
    }

    fn encode(&self, event: &AuditEvent) -> Vec<u8> {
        syslog_message(&self.header, &event.time, &to_xml(event, &self.source))
    }
}

/// The host name for the syslog header and the default `AuditSourceID`.
fn hostname() -> String {
    let from_env = std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).ok();
    let from_file = || std::fs::read_to_string("/etc/hostname").ok();
    from_env
        .or_else(from_file)
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// A started pipeline. [`AuditRuntime::stop`] records Application Stop and
/// waits for the queue to be written.
pub struct AuditRuntime {
    sink: AuditSink,
    identity: Arc<Identity>,
    log: Arc<AuditLog>,
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
    maintenance: JoinHandle<()>,
}

impl AuditRuntime {
    /// Start the pipeline when a destination is configured; `None` otherwise.
    /// Records Application Start. Fails when the repository cannot be opened:
    /// an instance configured to audit does not run without its audit trail.
    pub fn start(config: &Config) -> Result<Option<Self>> {
        let Some(repo_cfg) = config.audit_repository() else { return Ok(None) };
        let path = repo_cfg.db.clone().expect("resolve_paths sets the audit db path");
        let repo = Arc::new(tokio::task::block_in_place(|| AuditRepo::open(&path, repo_cfg.max_message))?);
        info!(db = %path.display(), "Audit repository opened");

        let identity = Arc::new(Identity::from_config(config));
        let (sink, rx) = AuditSink::channel(QUEUE);
        let (stop, stop_rx) = oneshot::channel();
        let log = Arc::new(AuditLog::new(Arc::clone(&repo), path));
        let task = tokio::spawn(run(rx, stop_rx, repo, Arc::clone(&identity), sink.drop_counter()));
        let runtime = AuditRuntime {
            maintenance: tokio::spawn(maintain(
                Arc::clone(&log),
                repo_cfg.retain_days,
                sink.clone(),
                identity.application.clone(),
            )),
            sink,
            identity,
            log,
            stop,
            task,
        };
        runtime.sink.emit(runtime.application_activity(AppAction::Start));
        Ok(Some(runtime))
    }

    /// The repository, for the admin page.
    pub fn log(&self) -> &Arc<AuditLog> {
        &self.log
    }

    pub fn sink(&self) -> &AuditSink {
        &self.sink
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    fn application_activity(&self, action: AppAction) -> AuditEvent {
        AuditEvent::now(EventKind::ApplicationActivity {
            action,
            application: self.identity.application.clone(),
            launcher: None,
        })
    }

    pub async fn stop(self) {
        self.maintenance.abort();
        self.sink.emit(self.application_activity(AppAction::Stop));
        let _ = self.stop.send(());
        match tokio::time::timeout(DRAIN_TIMEOUT, self.task).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!(error = %e, "Audit writer failed"),
            Err(_) => warn!("Audit writer did not finish in time; queued events may be lost"),
        }
    }
}

async fn run(
    mut rx: mpsc::Receiver<AuditEvent>,
    mut stop: oneshot::Receiver<()>,
    repo: Arc<AuditRepo>,
    identity: Arc<Identity>,
    dropped: Arc<AtomicU64>,
) {
    loop {
        let first = tokio::select! {
            biased;
            event = rx.recv() => event,
            _ = &mut stop => None,
        };
        let Some(first) = first else { break };
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(event) => batch.push(event),
                Err(_) => break,
            }
        }
        write(&repo, &identity, &dropped, batch).await;
    }
    // Stopping: whatever is still queued, including Application Stop.
    let mut rest = Vec::new();
    while let Ok(event) = rx.try_recv() {
        rest.push(event);
    }
    write(&repo, &identity, &dropped, rest).await;
}

async fn write(repo: &Arc<AuditRepo>, identity: &Identity, dropped: &AtomicU64, mut batch: Vec<AuditEvent>) {
    // Report losses ahead of the batch that follows them.
    let lost = dropped.swap(0, Ordering::Relaxed);
    if lost > 0 {
        warn!(lost, "Audit queue was full; events were dropped");
        batch.insert(0, dropped_alert(identity, lost));
    }
    if batch.is_empty() {
        return;
    }
    let n = batch.len();
    let messages: Vec<Incoming> = batch.iter().map(|e| Incoming::local(identity.encode(e))).collect();
    let repo = Arc::clone(repo);
    match tokio::task::spawn_blocking(move || repo.insert(messages)).await {
        Ok(Ok(seqs)) => debug!(count = n, last = seqs.last().copied(), "Audit records stored"),
        Ok(Err(e)) => error!(count = n, error = %format!("{e:#}"), "Audit records could not be stored"),
        Err(e) => error!(count = n, error = %e, "Audit writer task failed"),
    }
}

fn dropped_alert(identity: &Identity, lost: u64) -> AuditEvent {
    AuditEvent::now(EventKind::SecurityAlert {
        kind: AlertKind::AuditRecordingStopped,
        outcome: Outcome::MinorFailure,
        reporter: identity.application.clone(),
        performer: None,
        subject: AlertSubject::Uri("audit-queue".into()),
        detail: format!("{lost} audit events dropped: the audit queue was full"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::repo::Filter;

    fn config(dir: &std::path::Path, extra: &str) -> Config {
        let text = format!(
            "name = \"Test GW\"\n[frontend.scp]\nae_title = \"GW\"\n[atna]\nenterprise_site_id = \"Site\"\n[atna.repository]\ndb = '{}'\n{extra}",
            dir.join("audit.db").display()
        );
        toml::from_str(&text).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn records_start_events_and_stop() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(dir.path(), "");
        let rt = AuditRuntime::start(&cfg).unwrap().expect("repository configured");
        assert_eq!(rt.identity().source.audit_source_id, "Test GW");
        rt.sink().emit(dropped_alert(rt.identity(), 0));
        rt.stop().await;

        let repo = AuditRepo::open(&dir.path().join("audit.db"), 65536).unwrap();
        let records = repo.search(&Filter::default(), None, 10).unwrap();
        let events: Vec<_> = records.iter().rev().map(|r| r.event_id.clone().unwrap()).collect();
        assert_eq!(events, ["110100^DCM", "110113^DCM", "110100^DCM"]);
        assert!(records.iter().all(|r| r.parse_error.is_none() && r.source_id.as_deref() == Some("Test GW")));
        let start = repo.get(1).unwrap().unwrap();
        assert_eq!(start.event_types, ["110120^DCM"]);
        assert_eq!(start.participants[0].alt_user_id.as_deref(), Some("AETITLES=GW"));
        assert_eq!(start.site_id.as_deref(), Some("Site"));
        assert_eq!(repo.get(3).unwrap().unwrap().event_types, ["110121^DCM"]);
        assert_eq!(repo.verify(None).unwrap().broken, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn not_started_without_a_repository() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(AuditRuntime::start(&cfg).unwrap().is_none());
        let dir = tempfile::tempdir().unwrap();
        let off = config(dir.path(), "enabled = false\n");
        assert!(AuditRuntime::start(&off).unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropped_events_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Arc::new(AuditRepo::open(&dir.path().join("a.db"), 65536).unwrap());
        let identity = Identity::from_config(&toml::from_str("").unwrap());
        let dropped = AtomicU64::new(7);
        let start = AuditEvent::now(EventKind::ApplicationActivity {
            action: AppAction::Start,
            application: identity.application.clone(),
            launcher: None,
        });
        write(&repo, &identity, &dropped, vec![start]).await;
        let records = repo.search(&Filter::default(), None, 10).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].event_id.as_deref(), Some("110113^DCM"), "the alert comes first");
        let alert = String::from_utf8(repo.get(1).unwrap().unwrap().raw).unwrap();
        assert!(alert.contains("110133"), "{alert}");
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }
}
