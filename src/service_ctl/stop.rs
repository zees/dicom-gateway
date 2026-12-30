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
//! Stopping a Windows service that may take long to stop: what the service
//! reports to the SCM meanwhile, and how `service restart`, a reinstall and
//! `service uninstall` wait for it.
//!
//! No SCM types here, so the decisions are tested on every platform;
//! `crate::service` connects them to the SCM.

use anyhow::{anyhow, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;

// ── In the service ────────────────────────────────────────────────────────────

/// Call `report` with a rising checkpoint every `every`, from the moment a real
/// stop is requested. `signal` wakes for a restart too, and then nothing is
/// reported: the SCM refuses every stop sent to a service in STOP_PENDING,
/// whatever controls it accepts, so a restart that is waiting for associations
/// stays RUNNING, and a stop can still end it.
///
/// Never returns once it reports; it ends with the runtime.
pub async fn report_while_stopping(
    mut signal: watch::Receiver<bool>,
    stop_requested: Arc<AtomicBool>,
    every: Duration,
    mut report: impl FnMut(u32),
) {
    while !stop_requested.load(Ordering::SeqCst) {
        if signal.changed().await.is_err() {
            return;
        }
    }
    for checkpoint in 1..=u32::MAX {
        report(checkpoint);
        tokio::time::sleep(every).await;
    }
}

// ── In the command that stops it ──────────────────────────────────────────────

/// How long a stopping service that reports progress may go without any: this
/// many times its own wait hint, and at least [`STALL_FLOOR`]. Generous,
/// because its last steps (runtime shutdown, archive checkpoint, telemetry)
/// come after its last report, and giving up leaves the gateway down.
const STALL_HINTS: u32 = 4;
const STALL_FLOOR: Duration = Duration::from_secs(120);
/// The limit for a service that reports nothing, such as a build from before
/// progress was reported: it stays RUNNING until its associations have ended.
const SILENT_LIMIT: Duration = Duration::from_secs(900);
/// How often the user is told that the wait goes on.
const SAY_EVERY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    StartPending,
    StopPending,
    /// Running, or paused: a stop can be sent.
    Running,
}

/// One status query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    pub state: State,
    pub checkpoint: u32,
    pub wait_hint: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    SendStop,
    Wait,
    Stopped,
    /// No sign of progress for this long.
    GiveUp(Duration),
}

/// Decides from successive status queries whether to go on waiting. There is no
/// limit on the whole wait: with `shutdown_wait_limit = false` the service has
/// none either.
#[derive(Default)]
struct Waiter {
    /// The state and checkpoint last seen, and when they were first seen.
    last: Option<(State, u32, Instant)>,
    stop_accepted: bool,
}

impl Waiter {
    fn step(&mut self, now: Instant, seen: Observed) -> Step {
        let since = match self.last {
            Some((state, checkpoint, since)) if (state, checkpoint) == (seen.state, seen.checkpoint) => since,
            _ => now,
        };
        self.last = Some((seen.state, seen.checkpoint, since));

        // Running again after any other state is a new process, started by the
        // SCM's recovery actions. It has not been asked to stop.
        if seen.state != State::Running {
            self.stop_accepted = false;
        }
        if seen.state == State::Stopped {
            return Step::Stopped;
        }
        let quiet = now.saturating_duration_since(since);
        if quiet >= stall_limit(seen) {
            return Step::GiveUp(quiet);
        }
        if seen.state == State::Running && !self.stop_accepted {
            return Step::SendStop;
        }
        Step::Wait
    }
}

fn stall_limit(seen: Observed) -> Duration {
    let reports_progress = seen.checkpoint > 0 || !seen.wait_hint.is_zero();
    if seen.state == State::StopPending && reports_progress {
        (seen.wait_hint * STALL_HINTS).max(STALL_FLOOR)
    } else {
        SILENT_LIMIT
    }
}

/// The service to stop, and the clock and output used while waiting.
pub trait Target {
    fn query(&mut self) -> Result<Observed>;
    /// `false`: the service cannot take a stop in its present state.
    fn send_stop(&mut self) -> Result<bool>;
    fn now(&self) -> Instant;
    /// Sleep until the next query.
    fn pause(&mut self);
    fn say(&mut self, line: &str);
}

/// Stop the service and wait until it has stopped, for as long as it shows
/// progress. Returns at once if it is already stopped.
pub fn stop_and_wait(name: &str, target: &mut impl Target) -> Result<()> {
    let begun = target.now();
    let mut said: Option<Instant> = None;
    let mut waiter = Waiter::default();
    loop {
        let now = target.now();
        let seen = target.query()?;
        match waiter.step(now, seen) {
            Step::Stopped => return Ok(()),
            Step::GiveUp(quiet) => {
                return Err(anyhow!(
                    "Service '{name}' has not stopped and has shown no progress for {} s",
                    quiet.as_secs()
                ));
            }
            Step::SendStop => waiter.stop_accepted = target.send_stop()?,
            Step::Wait if said.is_none() => {
                target.say(&format!(
                    "Waiting for service '{name}' to stop. It first lets open DICOM associations and pipeline \
                     work finish, for up to [frontend.scp] shutdown_wait_limit_secs (900 s by default), or \
                     without a limit if shutdown_wait_limit = false."
                ));
                said = Some(now);
            }
            Step::Wait if said.is_some_and(|at| now.saturating_duration_since(at) >= SAY_EVERY) => {
                target.say(&format!(
                    "Still waiting for service '{name}' to stop ({} s).",
                    now.saturating_duration_since(begun).as_secs()
                ));
                said = Some(now);
            }
            Step::Wait => {}
        }
        target.pause();
    }
}

#[cfg(test)]
mod tests;
