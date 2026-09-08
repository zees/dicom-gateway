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
//! Background status and live-counter polling.
//!
//! Neither query elevates — `service status` reads systemd/SCM state that is
//! world-readable, and the observe socket belongs to the same user — so the
//! poll loop never raises a password or UAC prompt.

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Sender,
        Arc,
    },
    time::Duration,
};

use dicom_gateway::{
    instance::{observe_socket, Scope, ServiceStatus},
    observe_client::Client,
};

use super::model::Live;

/// Cadence while the window is open.
const ACTIVE_INTERVAL: Duration = Duration::from_secs(2);
/// Cadence when only the tray icon is showing — the counters are not on screen,
/// but the tray tooltip and icon still reflect them.
const IDLE_INTERVAL: Duration = Duration::from_secs(30);

pub struct Update {
    pub name: String,
    pub status: Result<ServiceStatus, String>,
    pub live: Option<Live>,
}

/// What the poll thread needs to know about one instance.
#[derive(Clone)]
pub struct Target {
    pub name: String,
    pub config: PathBuf,
    pub scope: Scope,
}

pub struct Poller {
    /// Replaced whenever the folder is rescanned or a scope changes.
    targets: Arc<std::sync::Mutex<Vec<Target>>>,
    /// Set while the egui window is visible, to pick the cadence.
    active: Arc<AtomicBool>,
    /// Set to request an immediate round, e.g. right after an action.
    wake: Arc<AtomicBool>,
}

impl Poller {
    /// `active` is the *starting* cadence, and must match whether a window is
    /// on screen right now.  Assuming `true` here would leave a tray that
    /// starts minimised — the ordinary case — polling every two seconds for
    /// the rest of the session: nothing calls [`Poller::set_active`] until a
    /// window is opened and closed again, so the idle cadence would never once
    /// be reached.
    pub fn spawn(
        tx: Sender<Update>,
        repaint: impl Fn() + Send + 'static,
        active: bool,
    ) -> Self {
        let targets: Arc<std::sync::Mutex<Vec<Target>>> = Arc::default();
        let active = Arc::new(AtomicBool::new(active));
        let wake = Arc::new(AtomicBool::new(true));

        let poller = Self {
            targets: Arc::clone(&targets),
            active: Arc::clone(&active),
            wake: Arc::clone(&wake),
        };

        std::thread::Builder::new()
            .name("tray-poll".into())
            .spawn(move || loop {
                let snapshot: Vec<Target> = targets
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();

                let mut sent = false;
                for target in snapshot {
                    let status = super::service::status(target.scope, &target.config);

                    // Probe the observe endpoint regardless of what the service
                    // manager says. An instance started by hand — the usual way
                    // during setup and debugging — is just as observable as one
                    // under systemd, and gating this on service state would grey
                    // out Observe for exactly the instance you most want to watch.
                    // Connecting to a socket nobody is listening on fails
                    // immediately, so the probe is cheap when it misses.
                    let live = fetch_live(&target.config);

                    if tx
                        .send(Update { name: target.name, status, live })
                        .is_err()
                    {
                        // The UI is gone; so is the reason to keep polling.
                        return;
                    }
                    sent = true;
                }

                if sent {
                    repaint();
                }

                let interval = if active.load(Ordering::Relaxed) {
                    ACTIVE_INTERVAL
                } else {
                    IDLE_INTERVAL
                };

                // Sleep in slices so an action can cut the wait short without a
                // condvar.
                let slice = Duration::from_millis(100);
                let mut waited = Duration::ZERO;
                while waited < interval {
                    if wake.swap(false, Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(slice);
                    waited += slice;
                }
            })
            .expect("cannot spawn the tray poll thread");

        poller
    }

    pub fn set_targets(&self, targets: Vec<Target>) {
        *self.targets.lock().unwrap_or_else(|e| e.into_inner()) = targets;
        self.poke();
    }

    /// Ask for an immediate round — used after an action so the row settles
    /// without waiting out the interval.
    pub fn poke(&self) {
        self.wake.store(true, Ordering::Relaxed);
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }
}

/// One request/response against a running instance's observe endpoint.
fn fetch_live(config: &std::path::Path) -> Option<Live> {
    let endpoint = observe_socket(config);
    let mut client = Client::connect(&endpoint).ok()?;
    let hello = client.hello().ok()?;
    let snapshot = client.poll(u64::MAX, u64::MAX).ok()?;

    Some(Live {
        pid: hello.pid,
        version: hello.version,
        scp_assocs: snapshot.scp_assocs.len(),
        http_active: snapshot.http_active,
        archive_active: snapshot.archive_active,
        scu_active: snapshot.scu_active,
        dw_backend_active: snapshot.dw_backend_active,
    })
}
