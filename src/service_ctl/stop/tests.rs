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
//! A scripted service on a fake clock stands in for the SCM.

use super::*;
use std::sync::Mutex;

const HINT: Duration = Duration::from_secs(30);

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn seen(state: State, checkpoint: u32, wait_hint: Duration) -> Observed {
    Observed { state, checkpoint, wait_hint }
}

const RUNNING: Observed = Observed { state: State::Running, checkpoint: 0, wait_hint: Duration::ZERO };
const STARTING: Observed = Observed { state: State::StartPending, checkpoint: 0, wait_hint: Duration::ZERO };
const STOPPED: Observed = Observed { state: State::Stopped, checkpoint: 0, wait_hint: Duration::ZERO };

/// `status` gives the service's status from the seconds since the start and
/// since each stop it accepted.
struct Fake<F> {
    start: Instant,
    elapsed: Duration,
    status: F,
    stops: Vec<Duration>,
    refused: u32,
    said: Vec<String>,
}

impl<F: Fn(u64, Option<u64>) -> Observed> Fake<F> {
    fn new(status: F) -> Self {
        Self { start: Instant::now(), elapsed: Duration::ZERO, status, stops: vec![], refused: 0, said: vec![] }
    }

    fn current(&self) -> Observed {
        let since_stop = self.stops.last().map(|at| (self.elapsed - *at).as_secs());
        (self.status)(self.elapsed.as_secs(), since_stop)
    }
}

impl<F: Fn(u64, Option<u64>) -> Observed> Target for Fake<F> {
    fn query(&mut self) -> Result<Observed> {
        assert!(self.elapsed < secs(100_000), "it waits forever");
        Ok(self.current())
    }
    fn send_stop(&mut self) -> Result<bool> {
        // As the SCM does: only a running service gets it.
        let accepted = self.current().state == State::Running;
        if accepted {
            self.stops.push(self.elapsed);
        } else {
            self.refused += 1;
        }
        Ok(accepted)
    }
    fn now(&self) -> Instant {
        self.start + self.elapsed
    }
    fn pause(&mut self) {
        self.elapsed += Duration::from_millis(250);
    }
    fn say(&mut self, line: &str) {
        self.said.push(line.to_string());
    }
}

/// A service of this build: a new checkpoint every 10 s until `drain` seconds
/// after the stop, then stopped.
fn draining(drain: u64) -> impl Fn(u64, Option<u64>) -> Observed {
    move |_, since_stop| match since_stop {
        None => RUNNING,
        Some(s) if s >= drain => STOPPED,
        Some(s) => seen(State::StopPending, (s / 10) as u32 + 1, HINT),
    }
}

#[test]
fn it_waits_far_past_the_default_limit_while_the_checkpoint_advances() {
    // 2 h: `shutdown_wait_limit = false`, or a larger limit.
    let mut service = Fake::new(draining(7200));
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!(service.elapsed, secs(7200));
    assert_eq!(service.stops.len(), 1, "one stop is enough");
}

#[test]
fn it_tells_the_user_why_it_waits_and_that_it_still_does() {
    let mut service = Fake::new(draining(150));
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!(service.said.len(), 3, "{:?}", service.said);
    assert!(service.said[0].contains("open DICOM associations"), "{:?}", service.said);
    assert!(service.said[1].contains("Still waiting") && service.said[1].contains("(60 s)"), "{:?}", service.said);
}

#[test]
fn an_already_stopped_service_needs_no_stop_and_no_message() {
    let mut service = Fake::new(|_, _| STOPPED);
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!((service.elapsed, service.stops.len(), service.said.len()), (Duration::ZERO, 0, 0));
}

#[test]
fn a_checkpoint_that_stalls_well_past_the_hint_ends_the_wait() {
    // Checkpoint 3 is first seen 20 s after the stop, and is the last.
    let mut service = Fake::new(|_, since_stop| match since_stop {
        None => RUNNING,
        Some(s) => seen(State::StopPending, (s / 10).min(2) as u32 + 1, HINT),
    });
    let error = stop_and_wait("s", &mut service).unwrap_err().to_string();
    assert!(error.contains("has not stopped") && error.contains("120 s"), "{error}");
    assert_eq!(service.elapsed, secs(20 + 120));
}

#[test]
fn the_last_steps_after_the_last_report_may_outlast_the_hint() {
    let mut service = Fake::new(|_, since_stop| match since_stop {
        None => RUNNING,
        Some(s) if s < 100 => seen(State::StopPending, 1, HINT),
        Some(_) => STOPPED,
    });
    stop_and_wait("s", &mut service).unwrap();
}

#[test]
fn an_older_service_that_reports_nothing_gets_the_silent_limit() {
    // Stays RUNNING while its associations end.
    let old = |stops_after: u64| {
        move |_, since_stop: Option<u64>| match since_stop {
            Some(s) if s >= stops_after => STOPPED,
            _ => RUNNING,
        }
    };
    let mut service = Fake::new(old(899));
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!(service.stops.len(), 1, "an accepted stop is not repeated");

    let mut service = Fake::new(old(u64::MAX));
    assert!(stop_and_wait("s", &mut service).is_err());
    assert_eq!(service.elapsed, SILENT_LIMIT);
}

#[test]
fn a_stop_pending_without_checkpoint_or_hint_counts_as_silent() {
    let mut service = Fake::new(|_, since_stop| match since_stop {
        None => RUNNING,
        Some(s) if s < 800 => seen(State::StopPending, 0, Duration::ZERO),
        Some(_) => STOPPED,
    });
    stop_and_wait("s", &mut service).unwrap();
}

#[test]
fn a_starting_service_is_stopped_once_it_runs() {
    let mut service = Fake::new(|t, since_stop| match (t, since_stop) {
        (0..5, _) => STARTING,
        (_, None) => RUNNING,
        (_, Some(0..3)) => seen(State::StopPending, 1, HINT),
        _ => STOPPED,
    });
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!((service.stops.as_slice(), service.refused), ([secs(5)].as_slice(), 0));
}

#[test]
fn a_service_the_scm_started_again_is_stopped_again() {
    // Its Stopped state fell between two queries.
    let mut service = Fake::new(|t, since_stop| match (t, since_stop) {
        (0, None) => RUNNING,
        (0..10, _) => seen(State::StopPending, 1, HINT),
        (10..12, _) => RUNNING,
        _ => STOPPED,
    });
    stop_and_wait("s", &mut service).unwrap();
    assert_eq!(service.stops, [secs(0), secs(10)]);
}

#[test]
fn a_running_service_that_never_takes_the_stop_ends_the_wait() {
    struct Refuses(Fake<fn(u64, Option<u64>) -> Observed>);
    impl Target for Refuses {
        fn query(&mut self) -> Result<Observed> {
            self.0.query()
        }
        fn send_stop(&mut self) -> Result<bool> {
            Ok(false)
        }
        fn now(&self) -> Instant {
            self.0.now()
        }
        fn pause(&mut self) {
            self.0.pause();
        }
        fn say(&mut self, line: &str) {
            self.0.say(line);
        }
    }
    let mut service = Refuses(Fake::new(|_, _| RUNNING));
    assert!(stop_and_wait("s", &mut service).is_err());
}

/// The checkpoints reported so far, the flag and signal a control handler
/// uses, and the reporting task.
type Reporter = (Arc<Mutex<Vec<u32>>>, Arc<AtomicBool>, watch::Sender<bool>, tokio::task::JoinHandle<()>);

fn reporter() -> Reporter {
    let (tx, rx) = watch::channel(false);
    let stop_requested = Arc::new(AtomicBool::new(false));
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&reports);
    let task = tokio::spawn(report_while_stopping(
        rx,
        Arc::clone(&stop_requested),
        Duration::from_millis(5),
        move |checkpoint| sink.lock().unwrap().push(checkpoint),
    ));
    (reports, stop_requested, tx, task)
}

async fn wait_for_reports(reports: &Mutex<Vec<u32>>, count: usize) {
    tokio::time::timeout(secs(30), async {
        while reports.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("STOP_PENDING is reported");
}

#[tokio::test]
async fn a_waiting_restart_stays_running_until_a_real_stop_arrives() {
    let (reports, stop_requested, tx, task) = reporter();
    // What the config and certificate watchers do.
    tx.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(reports.lock().unwrap().is_empty(), "STOP_PENDING would make the SCM refuse a stop");

    // What the control handler does. The signal's value does not change.
    stop_requested.store(true, Ordering::SeqCst);
    tx.send(true).unwrap();
    wait_for_reports(&reports, 3).await;
    task.abort();
    assert_eq!(reports.lock().unwrap()[..3], [1, 2, 3], "the checkpoint advances");
}

#[tokio::test]
async fn a_stop_is_reported_as_stop_pending() {
    let (reports, stop_requested, tx, task) = reporter();
    stop_requested.store(true, Ordering::SeqCst);
    tx.send(true).unwrap();
    wait_for_reports(&reports, 1).await;
    task.abort();
}
