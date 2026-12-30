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

//! The live feed: the hello, the snapshot and the server-sent events that keep
//! the page current.

use std::{convert::Infallible, time::Duration};

use axum::{
    extract::{Query, Request, State},
    response::sse::{Event, KeepAlive, Sse},
    Json,
};
use futures_util::{stream, Stream, StreamExt};
use serde::Deserialize;
use tracing::debug;

use dicom_gateway::snapshot::{Hello, Snapshot, PROTOCOL_VERSION};

use crate::tui::wire;

use super::server::{AdminState, SessionToken};

/// How often the live feed pushes a new snapshot.
///
/// Matches the TUI's own refresh: fast enough that a transfer appears while the
/// operator is still watching for it, slow enough that a browser left open all
/// day costs nothing measurable.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(super) struct Cursors {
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

pub(super) async fn api_hello(State(state): State<AdminState>) -> Json<Hello> {
    Json(hello(&state))
}

pub(super) async fn api_snapshot(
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

/// What a stop or restart in progress waits for, `null` when there is none. The
/// page that saved a configuration shows it while this run is still answering.
pub(super) async fn api_shutdown(State(state): State<AdminState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "waiting_for": waiting_for(&state) }))
}

/// See [`crate::shutdown::Shutdown::waiting_for`].
pub(super) fn waiting_for(state: &AdminState) -> Option<String> {
    let associations = state.gateway.scp_assocs.lock().unwrap_or_else(|e| e.into_inner()).len();
    state.gateway.shutdown.waiting_for(associations)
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
pub(super) async fn api_events(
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
