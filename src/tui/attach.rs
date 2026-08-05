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
//! Observe another process's gateway state with the ordinary TUI.
//!
//! The renderer takes `&GatewayState` and nothing else, so attaching is a
//! matter of keeping a local `GatewayState` fed from snapshots — there is no
//! second TUI to maintain, and the attached view cannot drift from the
//! embedded one.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{anyhow, Result};

use super::{
    render::AttachBanner,
    state::GatewayState,
    GatewayConfig, Subscriptions, TuiMode,
};
use crate::archive::SubscriptionRow;
use dicom_gateway::observe_client::{Client, ClientError, SubscriptionDto};

/// How often to ask the service for a delta.  Matches the render loop's own
/// 100 ms input poll closely enough to look live without being chatty.
const POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Backoff between reconnect attempts after the service goes away.
const RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

pub struct AttachSession {
    endpoint: PathBuf,
    client: Option<Client>,
    pid: u32,
    /// `None` while connected, else why we are retrying.
    disconnected: Option<String>,
    last_poll: Instant,
    since_log_seq: u64,
    since_xfer_seq: u64,
}

impl AttachSession {
    /// Connect and read the static configuration, which the caller needs to
    /// build the local `GatewayState` the renderer draws.
    pub fn connect(endpoint: &Path) -> Result<(Self, GatewayConfig)> {
        let mut client = Client::connect(endpoint).map_err(|e| match e {
            ClientError::NotRunning(_) => anyhow!(
                "No instance is listening on {}.\n\
                 Is the service running, and is [observe] enabled in its config?",
                endpoint.display()
            ),
            other => anyhow!("{other}"),
        })?;

        let hello = client.hello().map_err(|e| anyhow!("{e}"))?;
        let cfg = super::wire::config_from_dto(&hello.cfg);

        Ok((
            Self {
                endpoint: endpoint.to_path_buf(),
                client: Some(client),
                pid: hello.pid,
                disconnected: None,
                // Force the first poll to happen immediately.
                last_poll: Instant::now() - POLL_INTERVAL,
                since_log_seq: 0,
                since_xfer_seq: 0,
            },
            cfg,
        ))
    }

    pub fn banner(&self) -> AttachBanner {
        AttachBanner {
            pid: self.pid,
            disconnected: self.disconnected.clone(),
        }
    }

    /// Poll for a delta and merge it into `state`, or try to reconnect.
    ///
    /// Reconnecting rather than exiting matters: `Restart=on-failure` means the
    /// interesting instance is precisely the one that keeps going away.
    pub fn refresh(&mut self, state: &Arc<GatewayState>) {
        let due = if self.disconnected.is_some() {
            RECONNECT_INTERVAL
        } else {
            POLL_INTERVAL
        };
        if self.last_poll.elapsed() < due {
            return;
        }
        self.last_poll = Instant::now();

        if self.client.is_none() {
            self.reconnect();
            return;
        }

        let client = self.client.as_mut().expect("checked above");
        match client.poll(self.since_log_seq, self.since_xfer_seq) {
            Ok(snapshot) => {
                super::wire::apply(&snapshot, state);
                self.since_log_seq = snapshot.log_seq;
                self.since_xfer_seq = snapshot.xfer_seq;
                self.disconnected = None;
            }
            Err(e) => {
                self.disconnected = Some(e.to_string());
                self.client = None;
            }
        }
    }

    fn reconnect(&mut self) {
        let mut client = match Client::connect(&self.endpoint) {
            Ok(c) => c,
            Err(e) => {
                self.disconnected = Some(e.to_string());
                return;
            }
        };

        match client.hello() {
            Ok(hello) => {
                // A restarted service has a fresh ring buffer and fresh
                // sequence numbers; resume from zero rather than silently
                // showing nothing because the old high-water mark is ahead.
                self.pid = hello.pid;
                self.since_log_seq = 0;
                self.since_xfer_seq = 0;
                self.client = Some(client);
                self.disconnected = None;
            }
            Err(e) => self.disconnected = Some(e.to_string()),
        }
    }
}

/// The archive's row type lives in the gateway binary, so the conversion from
/// the wire type does too.
fn subscription_row(d: SubscriptionDto) -> SubscriptionRow {
    SubscriptionRow {
        id: d.id,
        status: d.status,
        criteria: d.criteria,
        reason: d.reason,
        endpoint: d.endpoint,
        payload_type: d.payload_type,
        headers: d.headers,
        created_at: d.created_at,
        error_message: d.error_message,
    }
}

/// Subscription source backed by the observe socket.
pub(crate) struct RemoteSubscriptions<'a>(pub &'a mut AttachSession);

impl Subscriptions for RemoteSubscriptions<'_> {
    fn list(&mut self) -> Result<Vec<SubscriptionRow>, String> {
        let Some(client) = self.0.client.as_mut() else {
            return Err("Disconnected from the instance.".into());
        };
        client
            .list_subscriptions()
            .map(|rows| rows.into_iter().map(subscription_row).collect())
            .map_err(|e| format!("Failed to load subscriptions: {e}"))
    }

    fn delete(&mut self, id: &str) -> Result<(), String> {
        let Some(client) = self.0.client.as_mut() else {
            return Err("Disconnected from the instance.".into());
        };
        client
            .delete_subscription(id)
            .map_err(|e| format!("Delete failed: {e}"))
    }
}

/// Entry point for `dicom-gateway attach`.
pub fn attach(endpoint: &Path) -> Result<()> {
    let (session, cfg) = AttachSession::connect(endpoint)?;
    let state = GatewayState::new(cfg);

    if !super::is_tty() {
        return Err(anyhow!(
            "attach renders a terminal UI — stdout is not a terminal.\n\
             Use `dicom-gateway attach --json` for a machine-readable snapshot."
        ));
    }

    // The observer has no gateway to shut down, so the stop channel exists only
    // to satisfy the shared loop signature and never fires.
    let (_stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let mut mode = TuiMode::Attached(session);

    super::run_tui_loop(state, &mut stop_rx, &mut mode)
}
