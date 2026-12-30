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
//! How a stop or restart ends the process: what it waits for, in which order the
//! listeners close, whether to restart, and how long the runtime gets.
//!
//! The SCP stops accepting first and waits for its open associations. DICOMweb and
//! the operator's pages (admin UI, archive browser, observe endpoint) keep serving
//! until that wait is over, so one open association does not take them offline.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{watch, Notify};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::tui::GatewayState;

/// How often a shutdown that is waiting says what for.
pub(crate) const PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// What HTTP requests still open get once DICOMweb stops accepting, when the
/// shutdown wait limit leaves them less: one that arrived just before is
/// answered, and a client that stopped reading cannot hold the process.
const HTTP_GRACE: Duration = Duration::from_secs(30);

/// The stop or restart in progress, if any; part of [`GatewayState`], so the
/// admin UI can say what the gateway is waiting for.
pub struct Shutdown {
    /// Set once the wait begins: when it ends, or `None` for no limit.
    deadline: OnceLock<Option<Instant>>,
    pages_stop: watch::Sender<bool>,
    /// Work a finished HTTP request left running.
    pub jobs: Arc<Jobs>,
}

impl Default for Shutdown {
    fn default() -> Self {
        Self { deadline: OnceLock::new(), pages_stop: watch::Sender::new(false), jobs: Arc::default() }
    }
}

impl Shutdown {
    /// Start the wait, or join the one already started: every part of a
    /// shutdown shares one deadline. A limit too large for the clock is none;
    /// `validate` refuses it, but a stop is no place to rely on that.
    pub(crate) fn begin(&self, limit: Option<Duration>) -> Option<Instant> {
        *self.deadline.get_or_init(|| limit.and_then(|limit| Instant::now().checked_add(limit)))
    }

    /// The stop signal of the admin UI, the archive browser and the observe
    /// endpoint: not the start of the shutdown, but the end of its wait.
    pub(crate) fn pages_stop(&self) -> watch::Receiver<bool> {
        let mut rx = self.pages_stop.subscribe();
        // Listeners await a change before they look at the value.
        if *rx.borrow_and_update() {
            rx.mark_changed();
        }
        rx
    }

    pub(crate) fn stop_pages(&self) {
        self.pages_stop.send_replace(true);
    }

    /// What the shutdown is waiting for, for the admin UI; `None` when none is
    /// in progress. True of a stop and of a restart alike.
    pub(crate) fn waiting_for(&self, associations: usize) -> Option<String> {
        let deadline = *self.deadline.get()?;
        Some(describe_wait(
            associations,
            self.jobs.open(),
            deadline.map(|d| d.saturating_duration_since(Instant::now())),
        ))
    }
}

fn describe_wait(associations: usize, jobs: usize, left: Option<Duration>) -> String {
    let count = |n: usize, one: &str, many: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    };
    let what: Vec<String> = [
        count(associations, "open DICOM connection (association)", "open DICOM connections (associations)"),
        count(jobs, "background job (a send or a patient change)", "background jobs (sends or patient changes)"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let what = if what.is_empty() { "work it has already accepted".to_string() } else { what.join(" and ") };
    let limit = match left.map(|l| l.as_secs()) {
        None => "There is no time limit ([frontend.scp] shutdown_wait_limit is off).".to_string(),
        Some(0..=1) => "The time limit is reached, so it is closing what is still open.".to_string(),
        Some(secs @ 2..120) => format!("It waits at most {secs} seconds more, then closes what is still open."),
        Some(secs) => format!("It waits at most {} minutes more, then closes what is still open.", secs.div_ceil(60)),
    };
    format!(
        "The gateway is waiting for {what} to finish. {limit} \
         Until it has started again, it refuses new DICOM connections and the old configuration applies."
    )
}

/// Work started over HTTP that outlives its request, such as a SEND-RS delivery
/// answered with `202 Accepted`. A shutdown waits for it, and names what it gives
/// up on.
#[derive(Default)]
pub struct Jobs {
    list: Mutex<JobList>,
    ended: Notify,
}

#[derive(Default)]
struct JobList {
    next: u64,
    open: BTreeMap<u64, String>,
}

/// One running job; dropping it ends the job.
pub struct JobGuard {
    jobs: Arc<Jobs>,
    id: u64,
}

impl Jobs {
    /// Count a job from here. `what` names it in the log: no patient data.
    pub fn begin(self: &Arc<Self>, what: String) -> JobGuard {
        let mut list = self.lock();
        let id = list.next;
        list.next += 1;
        list.open.insert(id, what);
        JobGuard { jobs: Arc::clone(self), id }
    }

    fn lock(&self) -> MutexGuard<'_, JobList> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn open(&self) -> usize {
        self.lock().open.len()
    }

    /// The jobs still running that began before `mark`.
    fn begun_before(&self, mark: u64) -> Vec<String> {
        self.lock().open.range(..mark).map(|(_, what)| what.clone()).collect()
    }

    /// Wait for the jobs running now, but not for ones that begin meanwhile, so
    /// clients that keep starting jobs cannot hold a shutdown. `false` when some
    /// were still running at `deadline`.
    async fn wait_for_current(&self, deadline: Option<Instant>) -> bool {
        let mark = self.lock().next;
        let running = self.begun_before(mark);
        if running.is_empty() {
            return true;
        }
        info!(jobs = ?running, "Waiting for background jobs to finish");
        let mut progress = tokio::time::interval_at(Instant::now() + PROGRESS_EVERY, PROGRESS_EVERY);
        loop {
            // Registered before the list is read, so a job that ends in
            // between still wakes this waiter.
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            let running = self.begun_before(mark);
            if running.is_empty() {
                info!("Background jobs have finished");
                return true;
            }
            tokio::select! {
                () = ended => {}
                _ = progress.tick() => info!(jobs = ?running, "Still waiting for background jobs to finish"),
                () = sleep_until_or_never(deadline) => return false,
            }
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.jobs.lock().open.remove(&self.id);
        self.jobs.ended.notify_waiters();
    }
}

pub(crate) async fn sleep_until_or_never(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The SCP's place in [`serve`] for an instance without one: waits for the stop
/// signal, and has nothing to finish.
pub(crate) async fn no_scp(mut stop: watch::Receiver<bool>) -> Result<()> {
    // An error means every sender is gone, which is a stop too.
    let _ = stop.wait_for(|stopping| *stopping).await;
    Ok(())
}

/// Run the SCP and the DICOMweb server until the instance stops, and close them
/// in order: `scp` ends by itself once its associations have; then the jobs
/// running at that point; then `web`, told through `stop_web`; then the
/// operator's pages. An SCP that fails brings the rest down with it, and a web
/// server that fails ends the wait at once.
pub(crate) async fn serve(
    gateway: &GatewayState,
    limit: Option<Duration>,
    scp: impl Future<Output = Result<()>>,
    web: impl Future<Output = Result<()>>,
    stop_web: watch::Sender<bool>,
) -> Result<()> {
    serve_with_grace(gateway, limit, scp, web, stop_web, HTTP_GRACE).await
}

/// [`serve`] with [`HTTP_GRACE`] as an argument, for the tests.
async fn serve_with_grace(
    gateway: &GatewayState,
    limit: Option<Duration>,
    scp: impl Future<Output = Result<()>>,
    web: impl Future<Output = Result<()>>,
    stop_web: watch::Sender<bool>,
    grace: Duration,
) -> Result<()> {
    let shutdown = &gateway.shutdown;
    let wait = async {
        scp.await?;
        let deadline = shutdown.begin(limit);
        shutdown.jobs.wait_for_current(deadline).await;
        anyhow::Ok(deadline)
    };
    tokio::pin!(wait, web);
    let mut web_running = true;
    let waited = loop {
        tokio::select! {
            biased;
            waited = &mut wait => break waited,
            ended = &mut web, if web_running => {
                ended?;
                web_running = false;
            }
        }
    };

    stop_web.send_replace(true);
    let grace = Instant::now() + grace;
    let deadline = match &waited {
        Ok(deadline) => deadline.map(|d| d.max(grace)),
        Err(_) => Some(grace),
    };
    let mut web_result = Ok(());
    if web_running {
        tokio::select! {
            ended = &mut web => web_result = ended,
            () = sleep_until_or_never(deadline) => {
                warn!(open = gateway.http_active.load(Ordering::Relaxed),
                      "HTTP requests still running at the shutdown wait limit; not waiting for them");
            }
        }
    }
    // Last of all, so an operator can follow the whole wait. A page may have
    // started a job until now.
    shutdown.stop_pages();
    if !shutdown.jobs.wait_for_current(deadline).await {
        warn!(jobs = ?shutdown.jobs.begun_before(u64::MAX),
              "Background jobs still running at the shutdown wait limit; they are not completed");
    }
    waited.and(web_result)
}

/// How long a stop gives tasks still on the runtime, once the frontends have
/// returned, before the process exits without them.
pub(crate) const RUNTIME_SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

/// End the runtime without waiting forever. `Runtime`'s `Drop` waits for every
/// task, including an association handler that the shutdown wait limit gave
/// up on (one stuck in dicom-ul's `accept_tls`), and a stop would then
/// never exit.
pub(crate) fn shut_down_runtime(rt: tokio::runtime::Runtime) {
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_LIMIT);
}

/// Whether a shutdown should end in a restart: a watcher asked for one and no
/// stop was asked for. A stop that arrives while a restart is draining, or in
/// the watcher's pause before it signals, ends the process instead.
pub(crate) fn restart_wanted(restart_requested: &AtomicBool, stop_requested: &AtomicBool) -> bool {
    restart_requested.load(Ordering::SeqCst) && !stop_requested.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod restart_tests {
    use super::restart_wanted;
    use std::sync::atomic::AtomicBool;

    /// A stop wins over a restart, whichever came first.
    #[test]
    fn a_restart_happens_only_when_asked_for_and_no_stop_was() {
        for (restart, stop, expected) in [(false, false, false), (true, false, true), (false, true, false), (true, true, false)] {
            assert_eq!(
                restart_wanted(&AtomicBool::new(restart), &AtomicBool::new(stop)),
                expected,
                "restart={restart} stop={stop}"
            );
        }
    }
}

#[cfg(test)]
mod runtime_shutdown_tests {
    use super::{shut_down_runtime, RUNTIME_SHUTDOWN_LIMIT};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// A task that never returns (here, blocked in `block_in_place`, as a
    /// handler stuck in dicom-ul's accept_tls is) does not hold the runtime's
    /// shutdown past the limit.
    #[test]
    fn a_stuck_task_does_not_hold_the_runtime_shutdown() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (started, wait_started) = mpsc::channel();
        let held = Arc::clone(&release);
        rt.spawn(async move {
            tokio::task::block_in_place(|| {
                started.send(()).unwrap();
                while !held.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        });
        wait_started.recv().unwrap();

        let (done, wait_done) = mpsc::channel();
        let begun = Instant::now();
        std::thread::spawn(move || {
            shut_down_runtime(rt);
            let _ = done.send(());
        });
        let returned = wait_done.recv_timeout(RUNTIME_SHUTDOWN_LIMIT + Duration::from_secs(5));
        release.store(true, Ordering::SeqCst);
        returned.expect("shut_down_runtime returned with a task still stuck");
        assert!(begun.elapsed() >= RUNTIME_SHUTDOWN_LIMIT - Duration::from_millis(100), "it waited for the limit first");
    }
}
