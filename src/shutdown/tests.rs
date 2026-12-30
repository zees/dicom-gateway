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
//! Stopping a whole instance: what still answers while the SCP waits, and what
//! ends the wait. Each test runs `run_frontend` with real listeners on loopback.

use super::*;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;

const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";
/// Well above what any of these stops takes, well below every limit configured.
const SOON: Duration = Duration::from_secs(10);

fn free_addr() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
}

/// A running instance: `mode`, a local archive, the admin UI and the archive browser.
struct Instance {
    dimse: SocketAddr,
    web: SocketAddr,
    admin: SocketAddr,
    browser: SocketAddr,
    gateway: Arc<GatewayState>,
    stop: watch::Sender<bool>,
    running: tokio::task::JoinHandle<Result<()>>,
    _dir: tempfile::TempDir,
}

impl Instance {
    /// `scp` is added to `[frontend.scp]`.
    fn spawn(mode: &str, dimse: SocketAddr, scp: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (web, admin, browser) = (free_addr(), free_addr(), free_addr());
        let text = format!(
            "[frontend]\nmode = \"{mode}\"\n\
             [frontend.scp]\nhost = \"127.0.0.1\"\nport = {}\n{scp}\n\
             [frontend.dicomweb]\nbind_addr = \"{web}\"\n\
             [backend]\nmode = \"archive\"\n\
             [archive]\ndir = '{}'\nbrowser = true\nbrowser_bind_addr = \"{browser}\"\n\
             [admin]\nenabled = true\nbind_addr = \"{admin}\"\n",
            dimse.port(),
            dir.path().join("archive").display(),
        );
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, &text).unwrap();
        let config: crate::config::Config = toml::from_str(&text).unwrap();
        crate::config::validate(&config).unwrap();

        let gateway = GatewayState::new(crate::build_gateway_config(&config, &config_path));
        let (stop, stop_rx) = watch::channel(false);
        let admin_opts = crate::admin::prepare(&config, &config_path).expect("the admin UI is on");
        crate::admin::spawn(admin_opts, Arc::clone(&gateway), gateway.shutdown.pages_stop());
        let browser_opts = crate::archive_browser::prepare(&config).expect("the archive browser is on");
        crate::archive_browser::spawn(browser_opts, &config_path, Arc::clone(&gateway), gateway.shutdown.pages_stop());
        let running = tokio::spawn(crate::run_frontend(
            config,
            dir.path().to_path_buf(),
            stop_rx,
            Arc::clone(&gateway),
        ));
        Self { dimse, web, admin, browser, gateway, stop, running, _dir: dir }
    }

    async fn start(mode: &str, scp: &str) -> Self {
        let instance = Self::spawn(mode, free_addr(), scp);
        until("every listener is up", || instance.serving()).await;
        instance
    }

    /// Whether DICOMweb, the admin UI and the archive browser all answer.
    async fn serving(&self) -> bool {
        for url in [
            format!("http://{}/dicomweb/health", self.web),
            format!("http://{}/health", self.admin),
            format!("http://{}/", self.browser),
        ] {
            if get(&url).await.is_none_or(|(status, _)| status != 200) {
                return false;
            }
        }
        true
    }

    /// A peer that connects and says nothing: an open association to the gateway,
    /// which has accepted it when this returns.
    async fn hold_association(&self) -> TcpStream {
        let mut peer = None;
        until("the SCP is up", || {
            peer = TcpStream::connect(self.dimse).ok();
            std::future::ready(peer.is_some())
        })
        .await;
        let peer = peer.unwrap();
        let addr = peer.local_addr().unwrap().to_string();
        let admitted = || self.gateway.scp_assocs.lock().unwrap().iter().any(|a| a.peer_addr == addr);
        until("the association is open", || async { admitted() }).await;
        peer
    }

    /// Put one instance (study 1.1) in the archive.
    fn store_a_study(&self) {
        use dicom_core::{DataElement, PrimitiveValue, VR};
        use dicom_dictionary_std::tags;
        let mut obj = dicom_object::InMemDicomObject::new_empty();
        for (tag, vr, value) in [
            (tags::SOP_CLASS_UID, VR::UI, "1.2.840.10008.5.1.4.1.1.2"),
            (tags::SOP_INSTANCE_UID, VR::UI, "1.1.1.1"),
            (tags::PATIENT_ID, VR::LO, "TEST"),
            (tags::STUDY_INSTANCE_UID, VR::UI, "1.1"),
            (tags::SERIES_INSTANCE_UID, VR::UI, "1.1.1"),
        ] {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(value)));
        }
        let bytes = crate::dimse::scp::pdu::encode_dataset(&obj, EXPLICIT_VR_LE).unwrap();
        let meta = crate::archive::extract_instance_metadata(&obj).unwrap();
        self.gateway.archive_store.get().unwrap().store_instance(&bytes, EXPLICIT_VR_LE, &meta).unwrap();
    }

    async fn ended(self) -> Result<()> {
        tokio::time::timeout(SOON, self.running).await.expect("the instance stopped").unwrap()
    }
}

async fn get(url: &str) -> Option<(u16, String)> {
    let response = reqwest::Client::new().get(url).send().await.ok()?;
    Some((response.status().as_u16(), response.text().await.ok()?))
}

async fn until<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let begun = Instant::now();
    while !check().await {
        assert!(begun.elapsed() < SOON, "not in time: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The states a stop finds in `mode = "both"`: the SCP closed and waiting, the
/// rest serving; then, once the association ends, everything closed.
#[tokio::test(flavor = "multi_thread")]
async fn web_and_pages_serve_until_the_last_association_ends() {
    let instance = Instance::start("both", "").await;
    let (web, admin, browser) = (instance.web, instance.admin, instance.browser);
    let status = format!("http://{admin}/api/shutdown");
    let (_, body) = get(&status).await.unwrap();
    assert_eq!(body, r#"{"waiting_for":null}"#, "nothing to wait for before a stop");

    let peer = instance.hold_association().await;
    instance.stop.send(true).unwrap();
    until("the SCP stops accepting", || async { TcpStream::connect(instance.dimse).is_err() }).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(instance.serving().await, "DICOMweb, the admin UI and the archive browser serve during the wait");
    assert!(!instance.running.is_finished());
    let (_, body) = get(&status).await.unwrap();
    assert!(body.contains("waiting for 1 open DICOM connection (association) to finish"), "{body}");
    assert!(body.contains("at most 15 minutes more"), "the default limit: {body}");
    let (_, page) = get(&format!("http://{admin}/config")).await.unwrap();
    assert!(page.contains("waiting for 1 open DICOM connection (association) to finish"), "the configuration page says so too");

    drop(peer);
    instance.ended().await.unwrap();
    for addr in [web, admin, browser] {
        until("the listeners close", || async { TcpStream::connect(addr).is_err() }).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_wait_limit_ends_the_wait_for_every_listener() {
    let instance = Instance::start("both", "idle_timeout_secs = 0\nshutdown_wait_limit_secs = 2").await;
    let _peer = instance.hold_association().await;
    let begun = Instant::now();
    instance.stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(instance.serving().await);
    instance.ended().await.unwrap();
    assert!(begun.elapsed() >= Duration::from_millis(1900), "not before the limit: {:?}", begun.elapsed());
}

/// The SCP alone (`mode = "dimse"`) keeps its pages for the wait too.
#[tokio::test(flavor = "multi_thread")]
async fn a_dimse_only_instance_keeps_the_admin_ui_for_the_wait() {
    let instance = Instance::spawn("dimse", free_addr(), "");
    let health = format!("http://{}/health", instance.admin);
    until("the admin UI is up", || async { get(&health).await.is_some() }).await;
    let peer = instance.hold_association().await;
    instance.stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(get(&health).await.is_some(), "the admin UI serves during the wait");
    drop(peer);
    instance.ended().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dicomweb_only_instance_stops_at_once() {
    let instance = Instance::start("dicom_web", "").await;
    let begun = Instant::now();
    instance.stop.send(true).unwrap();
    instance.ended().await.unwrap();
    assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
}

/// An SCP that cannot start takes DICOMweb and the pages down with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_scp_ends_the_instance_with_its_error() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let instance = Instance::spawn("both", taken.local_addr().unwrap(), "");
    let web = instance.web;
    let error = instance.ended().await.expect_err("the SCP port is taken");
    assert!(format!("{error:#}").contains("Cannot bind DICOM SCP"), "{error:#}");
    assert!(TcpStream::connect(web).is_err(), "DICOMweb is closed");
}

/// A destination that accepts the connection and never answers, so a send to it
/// lasts until the listener's connections are dropped.
struct SilentDestination {
    addr: SocketAddr,
    accepted: Arc<Mutex<Vec<TcpStream>>>,
}

impl SilentDestination {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::<Mutex<Vec<TcpStream>>>::default();
        let held = Arc::clone(&accepted);
        std::thread::spawn(move || {
            // One connection; the port then refuses the retries.
            held.lock().unwrap().push(listener.accept().unwrap().0);
        });
        Self { addr, accepted }
    }

    fn connected(&self) -> bool {
        !self.accepted.lock().unwrap().is_empty()
    }
}

/// A client told `202 Accepted` during the wait: the delivery is waited for,
/// with DICOMweb still up to ask about it.
async fn a_send_is_waited_for(send: impl AsyncFn(&Instance, SocketAddr)) {
    let instance = Instance::start("both", "").await;
    instance.store_a_study();
    let destination = SilentDestination::new();
    let peer = instance.hold_association().await;
    instance.stop.send(true).unwrap();
    until("the SCP stops accepting", || async { TcpStream::connect(instance.dimse).is_err() }).await;

    send(&instance, destination.addr).await;
    until("the send has reached its destination", || async { destination.connected() }).await;
    drop(peer);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!instance.running.is_finished(), "the instance waits for the send");
    assert!(instance.serving().await, "and serves meanwhile");

    destination.accepted.lock().unwrap().clear();
    instance.ended().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_send_rs_delivery_is_waited_for() {
    a_send_is_waited_for(async |instance, destination| {
        let url = format!(
            "http://{}/dicomweb/studies/1.1/series/send-requests/1.2.3?destination=http%3A%2F%2F{destination}%2Fstow",
            instance.web
        );
        let response = reqwest::Client::new().post(url).send().await.unwrap();
        assert_eq!(response.status().as_u16(), 202);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archive_browser_send_is_waited_for() {
    a_send_is_waited_for(async |instance, destination| {
        let response = reqwest::Client::new()
            .post(format!("http://{}/api/send", instance.browser))
            .header("Content-Type", "application/json")
            .body(format!(r#"{{"target":"PACS@{destination}","items":[{{"study":"1.1"}}]}}"#))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 202);
    })
    .await;
}

// ── The order and the limits, without listeners ───────────────────────────────

fn gateway() -> Arc<GatewayState> {
    let config: crate::config::Config = toml::from_str("").unwrap();
    GatewayState::new(crate::build_gateway_config(&config, Path::new("config.toml")))
}

const GRACE: Duration = Duration::from_millis(500);

/// A request that never ends holds the stop for the grace period, or for what is
/// left of the limit when that is longer.
#[tokio::test]
async fn an_http_request_that_never_ends_is_given_up_on() {
    for (limit, expected) in [(0, 500), (200, 500), (1000, 1000)] {
        let gateway = gateway();
        let (stop_web, _rx) = watch::channel(false);
        let begun = Instant::now();
        let stopped = serve_with_grace(
            &gateway,
            Some(Duration::from_millis(limit)),
            std::future::ready(Ok(())),
            std::future::pending(),
            stop_web,
            GRACE,
        );
        tokio::time::timeout(SOON, stopped).await.expect("the request does not hold the stop").unwrap();
        let took = begun.elapsed().as_millis();
        assert!((expected - 10..expected + 400).contains(&took), "limit {limit} ms: {took} ms");
    }
}

#[tokio::test]
async fn a_job_still_running_at_the_limit_is_given_up_on() {
    let gateway = gateway();
    let _job = gateway.shutdown.jobs.begin("a send".to_string());
    let (stop_web, _rx) = watch::channel(false);
    let stopped = serve_with_grace(
        &gateway,
        Some(Duration::from_millis(100)),
        std::future::ready(Ok(())),
        std::future::ready(Ok(())),
        stop_web,
        GRACE,
    );
    tokio::time::timeout(SOON, stopped).await.expect("the job does not hold the stop").unwrap();
    assert_eq!(gateway.shutdown.jobs.open(), 1);
}

/// Without a limit, clients that keep starting jobs must not hold the stop.
#[tokio::test]
async fn jobs_begun_during_the_wait_for_jobs_do_not_extend_it() {
    let jobs = Arc::<Jobs>::default();
    let first = jobs.begin("first".to_string());
    let waiting = tokio::spawn({
        let jobs = Arc::clone(&jobs);
        async move { jobs.wait_for_current(None).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _second = jobs.begin("second".to_string());
    assert!(!waiting.is_finished());
    drop(first);
    assert!(tokio::time::timeout(SOON, waiting).await.expect("only the first is waited for").unwrap());
}

#[tokio::test]
async fn a_failing_web_server_ends_the_wait() {
    let (stop_web, _rx) = watch::channel(false);
    let web = std::future::ready(Err(anyhow::anyhow!("no port")));
    let result = tokio::time::timeout(SOON, serve(&gateway(), None, std::future::pending(), web, stop_web)).await;
    assert_eq!(result.expect("it does not wait for the SCP").unwrap_err().to_string(), "no port");
}

/// A page that subscribes after the stop must not wait for another signal.
#[tokio::test]
async fn a_page_started_after_the_stop_sees_it() {
    let shutdown = Shutdown::default();
    let mut before = shutdown.pages_stop();
    shutdown.stop_pages();
    let mut after = shutdown.pages_stop();
    for rx in [&mut before, &mut after] {
        tokio::time::timeout(SOON, rx.changed()).await.expect("signalled").unwrap();
        assert!(*rx.borrow());
    }
}

#[tokio::test]
async fn a_limit_too_large_for_the_clock_is_no_limit() {
    assert_eq!(Shutdown::default().begin(Some(Duration::MAX)), None);
    // The largest number a configuration can hold. Windows' clock can represent that
    // time and macOS's cannot; on both, the wait does not end.
    let deadline = Shutdown::default().begin(Some(Duration::from_secs(i64::MAX as u64)));
    tokio::time::timeout(Duration::from_millis(50), sleep_until_or_never(deadline))
        .await
        .expect_err("the wait goes on");
    assert!(Shutdown::default().begin(Some(Duration::from_secs(86_400))).is_some());
}

#[test]
fn the_wait_is_described_by_what_is_open_and_when_it_ends() {
    let secs = |s| Some(Duration::from_secs(s));
    for (associations, jobs, left, expected) in [
        (0, 0, secs(900), "waiting for work it has already accepted to finish"),
        (1, 0, secs(900), "waiting for 1 open DICOM connection (association) to finish"),
        (2, 1, secs(900), "waiting for 2 open DICOM connections (associations) and 1 background job (a send or a patient change) to finish"),
        (0, 2, None, "waiting for 2 background jobs (sends or patient changes) to finish"),
        (1, 0, None, "no time limit"),
        (1, 0, secs(1), "limit is reached"),
        (1, 0, secs(2), "at most 2 seconds more"),
        (1, 0, secs(119), "at most 119 seconds more"),
        (1, 0, secs(120), "at most 2 minutes more"),
        (1, 0, secs(121), "at most 3 minutes more"),
    ] {
        let text = describe_wait(associations, jobs, left);
        assert!(text.contains(expected), "{text}");
    }
}
