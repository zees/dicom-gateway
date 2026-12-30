use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::StreamExt;

use super::{meter::*, recorder::*, request::*, stats::*, *};
use crate::backend::InstanceId;

/// Sleeps for `ms` and returns how long the sleep really took, in µs. These tests
/// use sleeps as stand-in work and assert against the measured durations, not
/// the nominal ones: macOS stretches short sleeps of a QoS-clamped process
/// (a launchd service, a CI runner) by 25-40 ms, which made nominal bounds fail
/// there while the accounting itself was right.
fn sleep_ms(ms: u64) -> u64 {
    let started = std::time::Instant::now();
    std::thread::sleep(std::time::Duration::from_millis(ms));
    elapsed_us(started)
}

fn elapsed_us(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// How far the meter's own clock may differ from the test's around the same work.
const SLACK_US: u64 = 5_000;
/// A read of a file-backed instance made while it is being sent counts as
/// file work and backend time, and is left out of the delivery around it.
#[tokio::test]
async fn streamed_reads_count_as_backend_and_file_not_delivery() {
    use std::sync::atomic::Ordering::Relaxed;

    let meter = OpMeter::start();
    let phases = meter.backend(async { BackendPhases::archive() }).await;
    let backend_before = meter.0.backend_us.load(Relaxed);
    let (read, rest) = meter.delivery(|| (phases.streamed_read(|| sleep_ms(30)), sleep_ms(10)));
    let file = meter.phase_total(Phase::File);
    let backend = meter.0.backend_us.load(Relaxed) - backend_before;
    let delivery = meter.0.delivery_us.load(Relaxed);
    assert!(
        file + SLACK_US >= read && backend + SLACK_US >= read,
        "file {file} µs, backend {backend} µs; the read took {read} µs"
    );
    assert!(
        delivery.abs_diff(rest) <= SLACK_US,
        "delivery {delivery} µs must leave the {read} µs read out (the rest took {rest} µs)"
    );
}

/// File work running several at once counts the wall time it covers, not
/// the sum of its durations — or parallel reads would outgrow the backend
/// wait they are part of. Work one after the other still adds up.
#[tokio::test]
async fn overlapping_file_work_counts_the_wall_time_it_covers() {
    let meter = OpMeter::start();
    let phases = meter.backend(async { BackendPhases::archive() }).await;
    let started = std::time::Instant::now();
    let longest = std::thread::scope(|s| {
        let reads: Vec<_> = (0..4)
            .map(|_| {
                let phases = phases.clone();
                s.spawn(move || phases.file(|| sleep_ms(40)))
            })
            .collect();
        reads.into_iter().map(|r| r.join().unwrap()).max().unwrap()
    });
    let span = elapsed_us(started);
    let overlapped = meter.phase_total(Phase::File);
    assert!(
        overlapped + SLACK_US >= longest && overlapped <= span + SLACK_US,
        "four overlapping reads cover the wall time ({longest}..{span} µs), not the sum: {overlapped} µs"
    );

    let one_after_the_other = phases.file(|| sleep_ms(40)) + phases.file(|| sleep_ms(40));
    let sequential = meter.phase_total(Phase::File) - overlapped;
    assert!(
        sequential + SLACK_US >= one_after_the_other,
        "reads one after the other add up to {one_after_the_other} µs: {sequential} µs"
    );
}

/// C-STOREs sent over parallel associations count the wall time they
/// cover, or a parallel C-MOVE would report more delivery than it took.
/// Deliveries one after the other still add up.
#[test]
fn overlapping_deliveries_count_the_wall_time_they_cover() {
    use std::sync::atomic::Ordering::Relaxed;

    let meter = OpMeter::start();
    let started = std::time::Instant::now();
    let longest = std::thread::scope(|s| {
        let sends: Vec<_> = (0..2).map(|_| s.spawn(|| meter.delivery(|| sleep_ms(60)))).collect();
        sends.into_iter().map(|d| d.join().unwrap()).max().unwrap()
    });
    let span = elapsed_us(started);
    let overlapped = meter.0.delivery_us.load(Relaxed);
    assert!(
        overlapped + SLACK_US >= longest && overlapped <= span + SLACK_US,
        "two overlapping deliveries cover the wall time ({longest}..{span} µs), not the sum: {overlapped} µs"
    );

    let one_after_the_other = meter.delivery(|| sleep_ms(30)) + meter.delivery(|| sleep_ms(30));
    let sequential = meter.0.delivery_us.load(Relaxed) - overlapped;
    assert!(
        sequential + SLACK_US >= one_after_the_other,
        "deliveries one after the other add up to {one_after_the_other} µs: {sequential} µs"
    );
}

/// An operation that ends while a delivery is still open counts it up to
/// then, with the finished ones it overlaps.
#[test]
fn a_delivery_still_open_at_the_end_is_counted() {
    let perf = PerfRecorder::new();
    // The only gateway time here is between the meter's start and the first delivery
    // opening: two adjacent statements, timed as they really ran. A QoS-clamped host
    // can pause the thread right there for several ms.
    let before_start = std::time::Instant::now();
    let meter = OpMeter::start();
    let waiting = meter.open_delivery();
    let until_open = elapsed_us(before_start);
    let sent = meter.delivery(|| sleep_ms(60));
    perf.record_op(&meter, done(OpKind::CMove, Outcome::Success));
    sleep_ms(30);
    drop(waiting);

    let op = perf.report(0, 0, 0).ops.remove(0);
    assert!(op.delivery_us >= sent && op.delivery_us <= op.total_us, "{} of {} µs", op.delivery_us, op.total_us);
    // Sending charged to the gateway would bring at least the 60 ms delivery with it.
    assert!(
        op.gateway_us <= until_open + SLACK_US && op.gateway_us < sent,
        "the sending is not the gateway's own time: {} µs (start to first delivery took {until_open} µs, the \
         sending {sent} µs)",
        op.gateway_us
    );
}

/// Parallel retrieve associations count the wall time their phases cover,
/// not the sum of their durations, so the DIMSE split cannot outgrow the
/// backend wait it is part of. Associations one after the other add up.
#[tokio::test]
async fn overlapping_dimse_associations_count_the_wall_time_they_cover() {
    let meter = OpMeter::start();
    let phases = meter.backend(async { BackendPhases::dimse() }).await;
    let started = std::time::Instant::now();
    let longest = std::thread::scope(|s| {
        let handshakes: Vec<_> = (0..3)
            .map(|_| {
                let req = phases.request(RequestKind::CGet);
                s.spawn(move || {
                    let _driving = req.driver().enter();
                    dimse::associating(|| sleep_ms(40))
                })
            })
            .collect();
        handshakes.into_iter().map(|h| h.join().unwrap()).max().unwrap()
    });
    let span = elapsed_us(started);
    let overlapped = meter.phase_total(Phase::Associate);
    assert!(
        overlapped + SLACK_US >= longest && overlapped <= span + SLACK_US,
        "three overlapping handshakes cover the wall time ({longest}..{span} µs), not the sum: {overlapped} µs"
    );

    let mut one_after_the_other = 0;
    for _ in 0..2 {
        let req = phases.request(RequestKind::CGet);
        let _driving = req.driver().enter();
        one_after_the_other += dimse::associating(|| sleep_ms(40));
    }
    let sequential = meter.phase_total(Phase::Associate) - overlapped;
    assert!(
        sequential + SLACK_US >= one_after_the_other,
        "handshakes one after the other add up to {one_after_the_other} µs: {sequential} µs"
    );
}

/// The wait for the peer's first response and the bandwidth after it are
/// told apart, and the wait for the *consumer* to take an instance is
/// neither: it happens after the receive has returned, and is what
/// [`OpMeter::delivery`] counts. This is the regression test for a slow
/// WADO-RS client reading as a slow PACS.
#[tokio::test]
async fn a_slow_consumer_is_delivery_not_stream() {
    use std::sync::atomic::Ordering::Relaxed;

    let meter = OpMeter::start();
    let phases = meter.backend(async { BackendPhases::dimse() }).await;
    let mut req = phases.request(RequestKind::CGet);
    let (mut receives, mut consumed) = (0, 0);
    let thinking = {
        let _driving = req.driver().enter();
        dimse::requested();
        // The PACS thinks for 30 ms, then sends two instances of 10 ms
        // each; the consumer takes 50 ms over each of them.
        let thinking = dimse::receiving(|| sleep_ms(30));
        for _ in 0..2 {
            receives += dimse::receiving(|| sleep_ms(10));
            dimse::received(4096);
            consumed += meter.delivery(|| sleep_ms(50));
        }
        thinking
    };
    let wait = meter.phase_total(Phase::Wait);
    let stream = meter.phase_total(Phase::Stream);
    let delivery = meter.0.delivery_us.load(Relaxed);
    assert!(wait.abs_diff(thinking) <= SLACK_US, "the PACS thinking ({thinking} µs) is the wait: {wait} µs");
    assert!(stream.abs_diff(receives) <= SLACK_US, "only the receives ({receives} µs) are stream: {stream} µs");
    assert!(delivery + SLACK_US >= consumed, "the consumer's time ({consumed} µs) is delivery: {delivery} µs");

    // The row carries the first response and the bytes the drive reported.
    req.complete();
    req.dimse_status(0x0000);
    drop(req);
    let log = meter.0.request_log.lock().unwrap();
    let row = &log.rows.peek().unwrap().0 .0;
    assert_eq!(row.kind, RequestKind::CGet);
    assert_eq!(row.bytes_in, 8192);
    assert!(row.headers_us.is_some_and(|us| us >= 30_000), "headers_us {:?}", row.headers_us);
}


fn done(kind: OpKind, outcome: Outcome) -> OpDone {
    OpDone { kind, outcome, status: None, via: "test", peer: "PEER".into(), assoc_id: None }
}

#[test]
fn histogram_quantiles_are_within_one_bucket() {
    let mut h = Histogram::default();
    for ms in 1..=100u64 {
        h.add(ms * 1000);
    }
    let p50 = h.quantile(0.5, 100_000).unwrap();
    assert!((50_000..=55_000).contains(&p50), "p50 = {p50}");
    let p99 = h.quantile(0.99, 100_000).unwrap();
    assert!((99_000..=100_000).contains(&p99), "p99 = {p99}");
    assert_eq!(h.quantile(1.0, 100_000), Some(100_000), "clamped to the exact maximum");
    assert_eq!(Histogram::default().quantile(0.5, 0), None);
}

#[test]
fn histogram_handles_extremes() {
    let mut h = Histogram::default();
    h.add(0);
    h.add(u64::MAX - 1);
    assert_eq!(h.n, 2);
    assert_eq!(h.quantile(0.5, u64::MAX - 1), Some(2));
}

#[test]
fn window_drops_slots_older_than_five_minutes() {
    #[derive(Default, Clone)]
    struct Count(u64);
    impl Merge for Count {
        fn merge(&mut self, o: &Self) { self.0 += o.0; }
    }

    let mut w: Windowed<Count> = Windowed::default();
    w.record(0, |c| c.0 += 1);
    w.record(3, |c| c.0 += 10);
    assert_eq!(w.recent(4).0, 11);
    assert_eq!(w.recent(5).0, 10, "minute 0 has left the window");
    w.record(9, |c| c.0 += 100);
    assert_eq!(w.slots.len(), 1, "expired slots are freed on record");
    assert_eq!(w.total.0, 111, "the cumulative total keeps everything");
}

#[test]
fn failures_are_counted_but_not_timed() {
    let perf = PerfRecorder::new();
    perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Success));
    perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Failure));
    perf.record_op(&OpMeter::start(), done(OpKind::CFind, Outcome::Aborted));

    let report = perf.report(0, 0, 0);
    let s = &report.op_summary[0].total;
    assert_eq!((s.ok, s.failed, s.aborted), (1, 1, 1));
    assert!(s.p50_us.is_some());
    assert_eq!(report.op_summary[0].recent.ok, 1);
}

#[test]
fn meter_breakdown_reaches_the_record() {
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    meter.add_receive(Duration::from_millis(1));
    meter.add_backend(Duration::from_millis(2));
    meter.add_delivery(Duration::from_millis(3));
    meter.instances(4);
    meter.bytes(5000);
    meter.first();
    let first = meter.0.first_us.load(Ordering::Relaxed);
    meter.first();
    assert_eq!(meter.0.first_us.load(Ordering::Relaxed), first, "only the first call counts");
    std::thread::sleep(Duration::from_millis(10));
    perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

    let op = &perf.report(0, 0, 0).ops[0];
    assert_eq!((op.receive_us, op.backend_us, op.delivery_us), (1000, 2000, 3000));
    assert_eq!(op.gateway_us, op.total_us - 6000);
    assert_eq!((op.instances, op.bytes), (4, 5000));
    assert!(op.first_us.is_some());
    assert_eq!(op.kind, "c_get");
    assert_eq!(op.protocol, "dimse");
}

#[test]
fn script_time_is_its_own_phase_and_averaged_over_scripted_operations() {
    let perf = PerfRecorder::new();
    let before_meter = std::time::Instant::now();
    let meter = OpMeter::start();
    meter.add_backend(Duration::from_millis(2));
    meter.script(|| std::thread::sleep(Duration::from_millis(5)));
    perf.record_op(&meter, done(OpKind::CStore, Outcome::Success));
    let wall = elapsed_us(before_meter);
    perf.record_op(&OpMeter::start(), done(OpKind::CStore, Outcome::Success));

    let report = perf.report(0, 0, 0);
    let (scripted, plain): (Vec<_>, Vec<_>) = report.ops.iter().partition(|op| op.script_us.is_some());
    assert_eq!((scripted.len(), plain.len()), (1, 1));
    let script = scripted[0].script_us.unwrap();
    assert!(script >= 5000, "script {script}");
    // Gateway time is what is left of the operation after the phases. A host that
    // preempts the test between statements lengthens that remainder by tens of
    // ms, so it is bounded by the wall time the test itself saw outside the
    // script and backend phases, not by a fixed 1 ms. Counting the script as
    // gateway time would put 5+ ms above that bound.
    let outside = wall.saturating_sub(script).saturating_sub(scripted[0].backend_us);
    assert!(
        scripted[0].gateway_us <= outside + 1000,
        "script time is not gateway time: gateway {} µs, wall outside script and backend {outside} µs",
        scripted[0].gateway_us
    );
    let stats = &report.op_summary[0].total;
    assert!(stats.mean_script_us.unwrap() >= 5000, "averaged over the scripted operation only");
}

#[test]
fn cursors_return_only_newer_rows_until_a_reset() {
    let perf = PerfRecorder::new();
    for _ in 0..3 {
        perf.record_op(&OpMeter::start(), done(OpKind::Stow, Outcome::Success));
    }
    let first = perf.report(0, 0, 0);
    assert_eq!(first.ops.len(), 3);
    assert_eq!(first.op_seq, 3);
    assert!(perf.report(3, 0, 0).ops.is_empty());
    assert_eq!(perf.report(2, 0, 0).ops.len(), 1);

    perf.reset();
    perf.record_op(&OpMeter::start(), done(OpKind::Stow, Outcome::Success));
    let after = perf.report(3, 0, 0);
    assert_eq!(after.generation, 1);
    assert_eq!(after.ops.len(), 1, "a stale generation gets the whole current set");
    assert_eq!(after.ops[0].seq, 1);
    assert_eq!(after.op_summary[0].total.ok, 1);
}

#[test]
fn ring_keeps_the_newest_operations() {
    let perf = PerfRecorder::new();
    for _ in 0..(MAX_CLIENT_OPS + 5) {
        perf.record_op(&OpMeter::start(), done(OpKind::CEcho, Outcome::Success));
    }
    let report = perf.report(0, 0, 0);
    assert_eq!(report.ops.len(), MAX_CLIENT_OPS);
    assert_eq!(report.ops[0].seq, 6);
    assert_eq!(report.op_summary[0].total.ok, (MAX_CLIENT_OPS + 5) as u64, "aggregates are not capped");
    assert_eq!(report.clients[0].held, MAX_CLIENT_OPS as u64);
}

fn done_by(kind: OpKind, peer: &str) -> OpDone {
    OpDone { peer: peer.into(), ..done(kind, Outcome::Success) }
}

/// Every client keeps its own recent operations, so a busy one cannot
/// push a quiet one's out.
#[test]
fn a_busy_client_leaves_a_quiet_ones_operations_alone() {
    let perf = PerfRecorder::new();
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.0.9:51000"));
    for _ in 0..(3 * MAX_CLIENT_OPS) {
        perf.record_op(&OpMeter::start(), done_by(OpKind::CStore, "MODALITY"));
    }
    let report = perf.report(0, 0, 0);
    assert_eq!(report.ops.len(), MAX_CLIENT_OPS + 1);
    assert_eq!((report.ops[0].seq, report.ops[0].client.as_str()), (1, "ip:10.0.0.9"));
    assert!(report.ops.windows(2).all(|w| w[0].seq < w[1].seq), "oldest first across clients");
    assert_eq!(perf.report(1, 0, 0).ops.len(), MAX_CLIENT_OPS, "cursors still apply");
}

#[test]
fn clients_are_told_apart_by_ae_title_address_or_destination() {
    let perf = Arc::new(PerfRecorder::new());
    for (id, addr) in [(1, "10.0.0.1:4000"), (2, "10.0.0.2:4001"), (3, "10.0.0.1:4002")] {
        let mut assoc = AssocMeter::start(Arc::clone(&perf), id, addr.into(), "archive");
        assoc.established("VIEWER");
        assoc.record(&OpMeter::start(), OpKind::CFind, 0x0000);
    }
    perf.record_op(&OpMeter::start(), done_by(OpKind::WadoStudy, "10.0.0.5:50001"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::Fhir, "10.0.0.5:50002"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoSeries, "[::ffff:10.0.0.6]:50003"));
    perf.record_op(
        &OpMeter::start(),
        done_by(OpKind::SendRs, "https://user:secret@pacs.example:8443/dicomweb?x=1"),
    );

    let report = perf.report(0, 0, 0);
    let client = |id: &str| report.clients.iter().find(|c| c.id == id).unwrap_or_else(|| panic!("{id}"));
    let viewer = client("ae:VIEWER");
    assert_eq!((viewer.role.as_str(), viewer.held), ("ae", 3));
    assert_eq!(viewer.addrs, ["10.0.0.2", "10.0.0.1"], "most recent last, each once");
    let web = client("ip:10.0.0.5");
    assert_eq!(web.protocols, ["dicomweb", "fhir"]);
    assert_eq!((web.held, web.total.ok), (2, 2));
    client("ip:10.0.0.6");
    let dest = client("dest:pacs.example:8443");
    assert_eq!((dest.role.as_str(), dest.label.as_str()), ("destination", "pacs.example:8443"));
    assert_eq!(report.clients.len(), 4);
}

#[tokio::test]
async fn the_least_recently_active_client_is_forgotten_first() {
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    request(&meter, RequestKind::Wado, ok).await;
    perf.record_op(&meter, done_by(OpKind::WadoStudy, "10.0.0.1:1"));
    for i in 2..=MAX_CLIENTS {
        perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, &format!("10.0.0.{i}:1")));
    }
    // The first client comes back, so the second is now the idlest.
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.0.1:1"));
    assert_eq!(perf.lock().held_rows, 1);
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.1.1:1"));

    let report = perf.report(0, 0, 0);
    assert_eq!((report.clients.len(), report.clients_dropped), (MAX_CLIENTS, 1));
    assert!(report.clients.iter().all(|c| c.id != "ip:10.0.0.2"));
    assert!(report.clients.iter().any(|c| c.id == "ip:10.0.0.1"));
    assert_eq!(report.op_summary.iter().map(|s| s.total.ok).sum::<u64>(), MAX_CLIENTS as u64 + 2, "kept");

    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.1.2:1"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.1.3:1"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.1.4:1"));
    assert!(perf.report(0, 0, 0).clients.iter().any(|c| c.id == "ip:10.0.0.1"));
    for i in 5..=MAX_CLIENTS {
        perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, &format!("10.0.1.{i}:1")));
    }
    assert_eq!(perf.lock().held_rows, 0, "a forgotten client's rows are released");
}

#[test]
fn the_summary_follows_the_clients_asked_for() {
    let perf = PerfRecorder::new();
    perf.record_op(&OpMeter::start(), done_by(OpKind::CFind, "A"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::CFind, "B"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::CGet, "B"));
    perf.record_op(&OpMeter::start(), done_by(OpKind::QidoStudies, "10.0.0.1:1"));

    let summary = |ids: &[&str]| {
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        perf.report_for(0, 0, 0, &ids)
            .op_summary
            .into_iter()
            .map(|s| (s.kind, s.total.ok, s.recent.ok))
            .collect::<Vec<_>>()
    };
    let find = |n| ("c_find".to_string(), n, n);
    let get = ("c_get".to_string(), 1, 1);
    assert_eq!(summary(&["ae:A"]), [find(1)]);
    assert_eq!(summary(&["ae:A", "ae:B"]), [find(2), get.clone()]);
    assert_eq!(summary(&["ae:B", "nobody"]), [find(1), get]);
    assert_eq!(summary(&[]).len(), 3, "no clients named: all of them");
    assert!(summary(&["nobody"]).is_empty());

    let a = perf.report(0, 0, 0).clients.into_iter().find(|c| c.id == "ae:B").unwrap();
    assert_eq!((a.total.ok, a.recent.ok), (2, 2), "over all its operation kinds");
}

/// The list of operations holding rows is pruned as they leave, so it
/// stays bounded when the row budget is never reached.
#[tokio::test]
async fn operations_with_rows_are_not_tracked_after_they_leave() {
    let perf = PerfRecorder::new();
    for _ in 0..(2 * MAX_CLIENTS * MAX_CLIENT_OPS + 10) {
        let meter = OpMeter::start();
        request(&meter, RequestKind::Qido, ok).await;
        perf.record_op(&meter, done_by(OpKind::QidoStudies, "10.0.0.1:1"));
    }
    let inner = perf.lock();
    assert_eq!(inner.held_rows, MAX_CLIENT_OPS);
    assert!(inner.with_rows.len() <= 2 * MAX_CLIENTS * MAX_CLIENT_OPS, "{}", inner.with_rows.len());
}

/// The gateway's own C-STORE associations count their C-STOREs, file no
/// operations, and stay out of the inbound summary.
#[test]
fn outbound_associations_are_kept_apart() {
    let perf = Arc::new(PerfRecorder::new());
    {
        let mut assoc = AssocMeter::outbound(
            Arc::clone(&perf),
            3,
            "10.0.0.1:104".into(),
            "DEST",
            AssocPurpose::Destination,
        );
        assoc.established("DEST");
        assoc.stored(Some(100));
        assoc.stored(None);
        assoc.set_outcome(AssocOutcome::Released);
    }
    {
        let mut busy = AssocMeter::outbound(
            Arc::clone(&perf),
            4,
            "10.0.0.1:104".into(),
            "DEST",
            AssocPurpose::Destination,
        );
        busy.set_outcome(AssocOutcome::PeerBusy);
    }

    {
        // One the DIMSE backend opened to serve an operation, told apart
        // from the two above by its purpose.
        let assocs = OutboundAssocs::new(Arc::clone(&perf), Arc::new(AtomicU64::new(9)));
        let mut backend = assocs.start("10.0.0.2:104".into(), "PACS").expect("recorded");
        backend.established("PACS");
        backend.carried(3, 4096);
        backend.set_outcome(AssocOutcome::Released);
    }

    let report = perf.report(0, 0, 0);
    assert!(report.ops.is_empty());
    let a = &report.assocs[0];
    assert_eq!((a.direction.as_str(), a.peer_aet.as_str()), ("out", "DEST"));
    assert_eq!(a.purpose, "destination");
    assert_eq!((a.ops, a.instances, a.bytes), (2, 1, 100));
    let from_backend = &report.assocs[2];
    assert_eq!((from_backend.direction.as_str(), from_backend.purpose.as_str()), ("out", "backend"));
    assert_eq!((from_backend.assoc_id, from_backend.ops, from_backend.instances), (9, 1, 3));
    // An inbound one names no purpose.
    assert!(AssocMeter::start(Arc::clone(&perf), 1, "p".into(), "dimse").outbound.is_none());
    let busy = &report.assocs[1];
    assert_eq!((busy.outcome.as_str(), busy.peer_aet.as_str()), ("peer_busy", "DEST"));
    assert_eq!((report.out_assoc_summary.total.released, report.out_assoc_summary.total.failed), (2, 1));
    assert_eq!((report.assoc_summary.total.released, report.assoc_summary.total.failed), (0, 0));
}

#[test]
fn dropping_an_association_meter_records_it() {
    let perf = Arc::new(PerfRecorder::new());
    {
        let mut assoc = AssocMeter::start(Arc::clone(&perf), 7, "127.0.0.1:1".into(), "archive");
        assoc.established("SCU");
        let op = OpMeter::start();
        op.instances(2);
        op.bytes(100);
        assoc.record(&op, OpKind::CStore, 0x0000);
        assoc.record(&OpMeter::start(), OpKind::CStore, 0xA700);
        assoc.set_outcome(AssocOutcome::Released);
    }
    {
        let _never = AssocMeter::start(Arc::clone(&perf), 8, "127.0.0.1:2".into(), "archive");
    }

    let report = perf.report(0, 0, 0);
    assert_eq!(report.assocs.len(), 2);
    let a = &report.assocs[0];
    assert_eq!((a.assoc_id, a.ops, a.instances, a.bytes), (7, 2, 2, 100));
    assert_eq!(a.outcome, "released");
    assert_eq!(a.direction, "in");
    assert_eq!(a.peer_aet, "SCU");
    assert!(a.setup_us.is_some());
    assert_eq!(report.assocs[1].outcome, "negotiation_failed");
    assert_eq!(report.assoc_summary.total.released, 1);
    assert_eq!(report.assoc_summary.total.failed, 1);

    let ops = &report.ops;
    assert_eq!(ops.len(), 2);
    assert_eq!(ops[0].peer, "SCU");
    assert_eq!(ops[0].assoc_id, Some(7));
    assert_eq!(ops[1].outcome, "failure");
}

#[tokio::test]
async fn archive_phases_are_timed_only_inside_a_backend_call() {
    let perf = PerfRecorder::new();
    // The 4 ms sleep, as it really took: a QoS-clamped host stretches it by tens of ms.
    let woke_us = std::sync::atomic::AtomicU64::new(0);

    let meter = OpMeter::start();
    meter
        .backend(async {
            let phases = BackendPhases::archive();
            let inner = phases.clone();
            phases
                .spawn_blocking(move || inner.db(|| std::thread::sleep(Duration::from_millis(2))))
                .await
                .unwrap();
            // Work after the join is not pickup time. Long enough to stand
            // out from the coarse (~15.6 ms) timer wake-ups on Windows.
            phases.file(|| std::thread::sleep(Duration::from_millis(40)));
        })
        .await;
    // A result handed over that the operation's task is slow to pick up.
    meter
        .backend(async {
            BackendPhases::archive().handoff();
            let started = std::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(4)).await;
            woke_us.store(elapsed_us(started), std::sync::atomic::Ordering::Relaxed);
        })
        .await;
    perf.record_op(&meter, done(OpKind::WadoInstance, Outcome::Success));

    // Outside a backend call there is nobody to attribute the work to.
    let untouched = OpMeter::start();
    BackendPhases::archive().db(|| std::thread::sleep(Duration::from_millis(1)));
    perf.record_op(&untouched, done(OpKind::WadoInstance, Outcome::Success));

    let report = perf.report(0, 0, 0);
    let archive = report.ops[0].archive.as_ref().expect("phases recorded");
    assert!(archive.db_us >= 2000, "db {}", archive.db_us);
    assert!(archive.file_us >= 40_000, "file {}", archive.file_us);
    // Pickup covers at least the slow wake as it was measured. It also takes in the
    // time the operation's task needs to be polled again, which a clamped host
    // stretches by tens of ms, so the upper bound is the file work as measured:
    // pickup that swallowed the 40 ms of file work would reach `file_us`.
    let woke = woke_us.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        archive.resume_us + SLACK_US >= woke && archive.resume_us < archive.file_us,
        "pickup covers the slow wake ({woke} µs) only, not the file work ({} µs): {}",
        archive.file_us,
        archive.resume_us
    );
    assert!(
        report.ops[0].backend_us
            >= archive.db_us + archive.file_us + archive.queue_us + archive.resume_us,
        "the phases are part of the backend wait"
    );
    assert!(report.ops[1].archive.is_none());
    let stats = &report.op_summary[0].total;
    assert!(stats.mean_db_us.unwrap() >= 2000, "averaged over the timed operation only");
}

#[test]
fn details_name_the_scope_and_the_sop_classes_moved() {
    const RT_DOSE: &str = "1.2.840.10008.5.1.4.1.1.481.2";
    const RT_PLAN: &str = "1.2.840.10008.5.1.4.1.1.481.5";
    let perf = PerfRecorder::new();

    let single = OpMeter::start();
    single.scope(Some("1.2.3"), Some(" "), Some("*"));
    single.instance(RT_DOSE, "1.2.3.4.1");
    perf.record_op(&single, done(OpKind::WadoSeries, Outcome::Success));

    let many = OpMeter::start();
    many.scope_id(&InstanceId::Study { study_uid: "1.2.3".into() });
    many.instance(RT_DOSE, "1.2.3.4.1");
    many.instance(RT_PLAN, "1.2.3.4.2");
    many.instance(RT_DOSE, "1.2.3.4.3");
    perf.record_op(&many, done(OpKind::CGet, Outcome::Success));

    let ops = perf.report(0, 0, 0).ops;
    let (single, many) = (&ops[0], &ops[1]);
    assert_eq!(single.study_uid.as_deref(), Some("1.2.3"));
    assert_eq!(single.series_uid, None, "a blank key is not a scope");
    assert_eq!(single.sop_instance_uid.as_deref(), Some("1.2.3.4.1"), "the only instance moved");
    assert_eq!(single.sop_classes[0].name, "RT Dose Storage");

    assert_eq!(many.sop_instance_uid, None, "no single instance to name");
    assert_eq!(many.instances, 3);
    let classes: Vec<(&str, u64)> =
        many.sop_classes.iter().map(|c| (c.name.as_str(), c.count)).collect();
    assert_eq!(classes, [("RT Dose Storage", 2), ("RT Plan Storage", 1)]);
}

#[test]
fn kinds_match_the_table_the_config_editors_offer() {
    use crate::config::PERF_OPERATIONS;
    assert_eq!(OpKind::ALL.len(), PERF_OPERATIONS.len());
    for (i, (kind, op)) in OpKind::ALL.iter().zip(PERF_OPERATIONS).enumerate() {
        assert_eq!(kind.index(), i, "ALL is in declaration order");
        assert_eq!((kind.id(), kind.label()), (op.id, op.label));
        assert_eq!(OpKind::from_id(op.id), Some(*kind));
    }
}

#[test]
fn an_unrecorded_kind_leaves_no_trace_but_still_counts_on_its_association() {
    let perf = Arc::new(PerfRecorder::new());
    let unknown = perf.configure(&["c_echo".to_string(), "nonsense".to_string()]);
    assert_eq!(unknown, ["nonsense"]);
    {
        let mut assoc = AssocMeter::start(Arc::clone(&perf), 1, "127.0.0.1:1".into(), "archive");
        assoc.established("SCU");
        assoc.record(&OpMeter::start(), OpKind::CEcho, 0x0000);
        assoc.record(&OpMeter::start(), OpKind::CFind, 0x0000);
        assoc.set_outcome(AssocOutcome::Released);
    }

    let report = perf.report(0, 0, 0);
    assert_eq!(report.ops.len(), 1);
    assert_eq!(report.ops[0].kind, "c_find");
    assert!(report.op_summary.iter().all(|s| s.kind != "c_echo"));
    assert_eq!(report.assocs[0].ops, 2, "the association still carried both");
    let echo = report.kinds.iter().find(|k| k.kind == "c_echo").unwrap();
    assert!(!echo.recorded && echo.excluded_in_config);

    perf.set_recorded(OpKind::CEcho, true);
    perf.record_op(&OpMeter::start(), done(OpKind::CEcho, Outcome::Success));
    let report = perf.report(0, 0, 0);
    assert_eq!(report.ops.len(), 2, "switched back on until the next restart");
    let echo = report.kinds.iter().find(|k| k.kind == "c_echo").unwrap();
    assert!(echo.recorded && echo.excluded_in_config);
}

// ── DICOMweb backend requests ──────────────────────────────────────────

/// A request made in `meter`'s backend call, finished by `finish`.
async fn request(meter: &OpMeter, kind: RequestKind, finish: impl FnOnce(&mut BackendRequest)) {
    meter
        .backend(async {
            let mut request = BackendRequest::current(kind);
            request.target("GET", "http://pacs/dicomweb", "http://pacs/dicomweb/studies", &[]);
            finish(&mut request);
        })
        .await;
}

fn ok(request: &mut BackendRequest) {
    request.responded(200);
    request.complete();
}

/// Parallel downloads count the wall time they cover once, and stay part
/// of the backend wait around them.
#[tokio::test]
async fn overlapping_requests_count_each_phase_once() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    // What each request's sleeps really took, as (longest, sum) per phase: a clamped
    // host stretches them, and the three requests no longer line up exactly.
    let (server_max, server_sum, download_max, download_sum) =
        (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    meter
        .backend(async {
            let download = || async {
                let mut request = BackendRequest::current(RequestKind::Wado);
                request
                    .attempt(async {
                        let t = std::time::Instant::now();
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        let us = elapsed_us(t);
                        server_max.fetch_max(us, Relaxed);
                        server_sum.fetch_add(us, Relaxed);
                    })
                    .await;
                request.responded(200);
                request
                    .download(async {
                        let t = std::time::Instant::now();
                        tokio::time::sleep(Duration::from_millis(60)).await;
                        let us = elapsed_us(t);
                        download_max.fetch_max(us, Relaxed);
                        download_sum.fetch_add(us, Relaxed);
                    })
                    .await;
                request.received(1000);
                request.complete();
            };
            tokio::join!(download(), download(), download());
        })
        .await;
    perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

    let op = &perf.report(0, 0, 0).ops[0];
    let dw = op.dicomweb.as_ref().expect("DICOMweb phases recorded");
    // Each phase covers the union of the overlapping sleeps: at least the longest one,
    // and, counted once rather than per request, less than all three added up.
    let (server_max, server_sum) = (server_max.load(Relaxed), server_sum.load(Relaxed));
    let (download_max, download_sum) = (download_max.load(Relaxed), download_sum.load(Relaxed));
    assert!(
        dw.download_us + SLACK_US >= download_max && dw.download_us < download_sum,
        "three overlapping downloads: {} µs; longest {download_max} µs, sum {download_sum} µs",
        dw.download_us
    );
    assert!(
        dw.server_us + SLACK_US >= server_max && dw.server_us < server_sum,
        "server {} µs; longest {server_max} µs, sum {server_sum} µs",
        dw.server_us
    );
    assert_eq!((dw.requests, dw.bytes_in, dw.retries), (3, 3000, 0));
    // Server and download of different requests may overlap when the host wakes
    // them unevenly, so the backend wait is checked against the larger phase
    // plus what is left of the other.
    assert!(op.backend_us + SLACK_US >= dw.download_us.max(dw.server_us));
    assert_eq!(op.request_rows, 3);
    assert!(op.archive.is_none());
}

#[tokio::test]
async fn outside_an_operation_nothing_is_timed() {
    let mut request = BackendRequest::current(RequestKind::Qido);
    request.target("GET", "http://pacs", "http://pacs/studies", &[]);
    request.attempt(async {}).await;
    request.responded(200);
    request.received(10);
    request.complete();
    assert!(request.0.is_none());

    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    meter.backend(async {}).await;
    perf.record_op(&meter, done(OpKind::CFind, Outcome::Success));
    let report = perf.report(0, 0, 0);
    assert!(report.ops[0].dicomweb.is_none());
    assert!(report.request_summary.is_empty());
}

#[tokio::test]
async fn carry_and_scoped_make_the_meter_current_elsewhere() {
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    // A task spawned inside the backend call keeps the meter.
    meter
        .backend(async {
            let task = tokio::spawn(carry(async {
                let mut request = BackendRequest::current(RequestKind::Wado);
                ok(&mut request);
            }));
            task.await.unwrap();
        })
        .await;
    // Scoped: timed for the operation, but not backend time.
    let backend_before = meter.0.backend_us.load(Ordering::Relaxed);
    meter
        .scoped(async {
            let mut request = BackendRequest::current(RequestKind::Qido);
            request.attempt(tokio::time::sleep(Duration::from_millis(20))).await;
            ok(&mut request);
        })
        .await;
    assert_eq!(meter.0.backend_us.load(Ordering::Relaxed), backend_before, "scoped adds no backend time");
    // Outside a metered call a spawned task has nobody to time for.
    tokio::spawn(carry(async { assert!(BackendRequest::current(RequestKind::Wado).0.is_none()) }))
        .await
        .unwrap();

    perf.record_op(&meter, done(OpKind::CMove, Outcome::Success));
    let op = &perf.report(0, 0, 0).ops[0];
    let dw = op.dicomweb.as_ref().unwrap();
    assert_eq!(dw.requests, 2, "the carried request and the scoped one");
    assert!(dw.server_us >= 20_000, "server {}", dw.server_us);
}

#[tokio::test]
async fn rows_keep_failed_and_retried_requests_then_the_slowest() {
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    request(&meter, RequestKind::Wado, |r| {
        r.responded(404);
    })
    .await;
    meter
        .backend(async {
            let mut r = BackendRequest::current(RequestKind::Qido);
            r.retry_pause(async {}).await;
            ok(&mut r);
        })
        .await;
    // One slow clean request among many fast ones.
    meter
        .backend(async {
            let mut r = BackendRequest::current(RequestKind::Wado);
            r.download(tokio::time::sleep(Duration::from_millis(20))).await;
            ok(&mut r);
        })
        .await;
    for _ in 0..(MAX_ROWS_PER_OP + 10) {
        request(&meter, RequestKind::Wado, ok).await;
    }
    request(&meter, RequestKind::Wado, |r| r.responded(200)).await; // body never read
    perf.record_op(&meter, done(OpKind::CGet, Outcome::Success));

    let op = &perf.report(0, 0, 0).ops[0];
    assert_eq!(op.dicomweb.as_ref().unwrap().requests, MAX_ROWS_PER_OP as u64 + 14);
    let rows = perf.op_requests(op.seq, 0).unwrap();
    assert_eq!(rows.rows.len(), MAX_ROWS_PER_OP);
    assert_eq!(rows.rows_dropped, 14);
    let outcomes: Vec<&str> = rows.rows.iter().map(|r| r.outcome.as_str()).collect();
    assert_eq!(outcomes.iter().filter(|o| **o == "failed").count(), 1);
    assert_eq!(outcomes.iter().filter(|o| **o == "aborted").count(), 1);
    assert!(rows.rows.iter().any(|r| r.retries == 1), "the retried request is kept");
    assert!(
        rows.rows.iter().any(|r| r.done_us - r.queued_us >= 20_000),
        "the slowest clean request is kept"
    );
    assert!(rows.rows.windows(2).all(|w| w[0].queued_us <= w[1].queued_us), "sorted by start");
    assert_eq!(rows.rows[0].path, "/studies");

    let summary = &perf.report(0, 0, 0).request_summary;
    let wado = summary.iter().find(|s| s.kind == "wado").unwrap();
    assert_eq!((wado.total.count, wado.total.failed, wado.total.aborted), (MAX_ROWS_PER_OP as u64 + 13, 1, 1));
    let qido = summary.iter().find(|s| s.kind == "qido").unwrap();
    assert_eq!((qido.total.count, qido.total.retried), (1, 1));
    assert_eq!(qido.recent.count, 1);
    assert_eq!(summary[0].kind, "qido", "in declaration order");
}

#[tokio::test]
async fn the_row_budget_evicts_the_oldest_operations_first() {
    let perf = PerfRecorder::new();
    let ops_per_budget = MAX_HELD_ROWS / MAX_ROWS_PER_OP;
    // Spread over clients, so their rings hold every one of them.
    let peer = |i: usize| format!("SCU{}", i / MAX_CLIENT_OPS);
    for i in 0..ops_per_budget + 2 {
        let meter = OpMeter::start();
        for _ in 0..MAX_ROWS_PER_OP {
            request(&meter, RequestKind::Wado, ok).await;
        }
        perf.record_op(&meter, done_by(OpKind::CGet, &peer(i)));
    }
    let report = perf.report(0, 0, 0);
    let evicted: Vec<bool> = report.ops.iter().map(|op| op.rows_evicted).collect();
    assert_eq!(evicted[..2], [true, true]);
    assert!(evicted[2..].iter().all(|e| !e));
    assert_eq!(report.ops[0].request_rows, 0);
    assert!(report.ops[0].dicomweb.is_some(), "phases and counters stay");
    let first = perf.op_requests(report.ops[0].seq, 0).unwrap();
    assert!(first.rows_evicted && first.rows.is_empty());
    assert_eq!(first.requests, MAX_ROWS_PER_OP as u64);
    assert_eq!(perf.lock().held_rows, MAX_HELD_ROWS);

    // Operations leaving the rings release their rows.
    for i in (0..ops_per_budget + 2).step_by(MAX_CLIENT_OPS) {
        for _ in 0..MAX_CLIENT_OPS {
            perf.record_op(&OpMeter::start(), done_by(OpKind::CEcho, &peer(i)));
        }
    }
    assert_eq!(perf.lock().held_rows, 0);

    perf.reset();
    assert!(perf.op_requests(report.ops[5].seq, 0).is_none(), "gone after a reset");
    assert!(perf.report(0, 0, 0).request_summary.is_empty());
}

#[tokio::test]
async fn an_upload_is_timed_apart_from_the_server() {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::Arc;

    /// Sleeps and returns how long it really took, in µs. A QoS-clamped host
    /// stretches short sleeps by tens of ms, so the assertions below compare
    /// against what was actually slept, not the nominal 20 and 30 ms.
    async fn timed_sleep(ms: u64) -> u64 {
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(ms)).await;
        elapsed_us(started)
    }

    let slept_upload = Arc::new(AtomicU64::new(0));
    let slept_server = Arc::new(AtomicU64::new(0));
    let perf = PerfRecorder::new();
    let meter = OpMeter::start();
    meter
        .backend(async {
            let mut request = BackendRequest::current(RequestKind::Stow);
            let upload_clock = slept_upload.clone();
            let chunks = futures_util::stream::iter([
                Ok::<Bytes, std::io::Error>(Bytes::from_static(b"12345")),
                Ok(Bytes::from_static(b"678")),
            ])
            .then(move |chunk| {
                let upload_clock = upload_clock.clone();
                async move {
                    upload_clock.fetch_add(timed_sleep(20).await, Relaxed);
                    chunk
                }
            });
            let mut body = std::pin::pin!(request.upload(chunks));
            request
                .uploading(async {
                    while body.next().await.is_some() {}
                    // The server thinking once it has the whole body.
                    slept_server.fetch_add(timed_sleep(30).await, Relaxed);
                })
                .await;
            ok(&mut request);
        })
        .await;
    perf.record_op(&meter, done(OpKind::CStore, Outcome::Success));

    let op = &perf.report(0, 0, 0).ops[0];
    let dw = op.dicomweb.as_ref().unwrap();
    let (upload, server) = (slept_upload.load(Relaxed), slept_server.load(Relaxed));
    assert!(
        dw.upload_us.abs_diff(upload) <= SLACK_US,
        "upload {} µs, slept {upload} µs",
        dw.upload_us
    );
    assert!(
        dw.server_us.abs_diff(server) <= SLACK_US,
        "server {} µs, slept {server} µs",
        dw.server_us
    );
    assert_eq!(dw.bytes_out, 8);
    let row = &perf.op_requests(op.seq, 0).unwrap().rows[0];
    assert_eq!(row.bytes_out, 8);
    assert!(row.uploaded_us.unwrap() < row.headers_us.unwrap());
}

#[test]
fn statuses_map_to_outcomes() {
    assert_eq!(Outcome::from_dimse_status(0x0000), Outcome::Success);
    assert_eq!(Outcome::from_dimse_status(0xB000), Outcome::Warning);
    assert_eq!(Outcome::from_dimse_status(0x0107), Outcome::Warning);
    assert_eq!(Outcome::from_dimse_status(0xC000), Outcome::Failure);
    assert_eq!(Outcome::from_http_status(202, OpKind::Stow), Outcome::Warning);
    assert_eq!(Outcome::from_http_status(204, OpKind::WadoStudy), Outcome::Success);
    assert_eq!(Outcome::from_http_status(404, OpKind::Delete), Outcome::Failure);
}
