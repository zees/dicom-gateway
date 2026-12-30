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
//! Shutdown while associations are open. The states an association
//! can be in when shutdown arrives: none open; mid-association with more
//! to send; connected but silent. Each must end with `serve` returning,
//! and only the first may return before the association ends.
use super::{drain, serve, Associations};
use crate::config::Config;
use crate::dimse::scp::handler::tests::{scu_cfg, test_backend, test_gateway};
use crate::dimse::scu::client::{establish_association_cstore, IMPLICIT_VR_LE};
use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

fn config(toml_text: &str) -> Config {
    toml::from_str(toml_text).expect("test config parses")
}

#[tokio::test]
async fn drain_of_nothing_returns_at_once() {
    let mut none = Associations::default();
    tokio::time::timeout(Duration::from_millis(100), drain(&mut none, Duration::from_secs(10), None))
        .await
        .expect("an empty drain does not wait");
}

/// Start `serve` with `toml_text`, open an association and hold it
/// silent, then shut down. How long `serve` took to return, or `None`
/// if it was still waiting after `give_up`.
async fn shutdown_with_a_held_association(toml_text: &str, give_up: Duration) -> Option<Duration> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve(listener, config(toml_text), Arc::new(backend), stop_rx, test_gateway()));

    let (established, wait_established) = mpsc::channel();
    let (finished, wait_finished) = mpsc::channel::<()>();
    let scu = std::thread::spawn(move || {
        let assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())],
            None,
        )
        .unwrap();
        established.send(()).unwrap();
        let _ = wait_finished.recv();
        drop(assoc);
    });
    tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();

    let started = Instant::now();
    stop.send(true).unwrap();
    let ended = match tokio::time::timeout(give_up, server).await {
        Ok(joined) => {
            joined.unwrap().unwrap();
            Some(started.elapsed())
        }
        Err(_) => None,
    };
    finished.send(()).unwrap();
    scu.join().unwrap();
    ended
}

/// The wait limit closes an association that would otherwise hold a
/// shutdown for good (the idle timeout is off here, so nothing else would).
#[tokio::test(flavor = "multi_thread")]
async fn the_shutdown_wait_limit_closes_associations_still_open() {
    let took = shutdown_with_a_held_association(
        "[frontend.scp]\nidle_timeout_secs = 0\nshutdown_wait_limit = true\nshutdown_wait_limit_secs = 1\n",
        Duration::from_secs(10),
    )
    .await
    .expect("serve returned once the limit closed the association");
    assert!(took >= Duration::from_millis(900), "not before the limit: {took:?}");
    assert!(took < Duration::from_secs(4), "soon after the 1 s limit: {took:?}");
}

/// With the limit off, the same association holds the shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn with_the_limit_off_shutdown_waits_for_the_association() {
    let took = shutdown_with_a_held_association(
        "[frontend.scp]\nidle_timeout_secs = 0\nshutdown_wait_limit = false\nshutdown_wait_limit_secs = 1\n",
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(took, None, "still waiting 3 s after shutdown, past the 1 s that the switched-off limit names");
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_with_nothing_open_stops_at_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve(listener, config(""), Arc::new(backend), stop_rx, test_gateway()));

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("serve returned")
        .unwrap()
        .unwrap();
}

/// Shutdown arrives between instances of a
/// transfer. The rest of the transfer is stored, the release is answered,
/// and only then does `serve` return. A new connection is refused meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_mid_association_lets_the_transfer_finish() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve(listener, config(""), Arc::new(backend), stop_rx, test_gateway()));

    let (first_stored, wait_first) = mpsc::channel();
    let (go_on, wait_go) = mpsc::channel::<()>();
    let scu = std::thread::spawn(move || {
        let sop_class = CT_STORAGE.to_string();
        let mut assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(sop_class.clone(), IMPLICIT_VR_LE.to_string())],
            None,
        )
        .unwrap();
        let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
        execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.1", vec![0u8; 4].into(), 1, None).unwrap();
        first_stored.send(()).unwrap();
        wait_go.recv().unwrap();
        for (i, sop) in ["1.2.3.2", "1.2.3.3"].into_iter().enumerate() {
            execute_cstore(&mut assoc, pc_id, &sop_class, sop, vec![0u8; 4].into(), i as u16 + 2, None)
                .unwrap();
        }
        crate::test_support::release_ok(assoc.release());
    });

    tokio::task::spawn_blocking(move || wait_first.recv().unwrap()).await.unwrap();
    stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!server.is_finished(), "serve must wait for the open association");
    assert!(
        std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).is_err(),
        "nothing new is accepted once shutdown has begun"
    );

    go_on.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve returned once the association was released")
        .unwrap()
        .unwrap();
    tokio::task::spawn_blocking(move || scu.join()).await.unwrap().expect("SCU saw every response and the release");

    let stored: Vec<String> =
        store_calls.lock().unwrap().iter().map(|c| c.sop_instance_uid.clone()).collect();
    assert_eq!(stored, ["1.2.3.1", "1.2.3.2", "1.2.3.3"]);
}

/// A peer that connects and says nothing holds shutdown only until the
/// idle timeout, so the drain needs no deadline of its own.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_with_a_silent_peer_ends_at_the_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let cfg = config("[frontend.scp]\nidle_timeout_secs = 1\n");
    let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

    let silent = std::net::TcpStream::connect(addr).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    stop.send(true).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!server.is_finished(), "serve waits for the silent peer too");

    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("the idle timeout ended the silent association")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "ended by the 1 s idle timeout, not something slower");
    drop(silent);
}

/// An instance a close hook emits is stored before `serve` returns, so
/// a restart does not lose it after the sender saw a clean release.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_waits_for_what_a_close_hook_emits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("hooks.rhai"),
        r#"
        fn on_association_closed(ctx) {
            let ds = new_dataset();
            ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
            ds.set("SOPInstanceUID", "1.2.3.90");
            ds.set("StudyInstanceUID", "1.2.3");
            ctx.emit(ds);
        }
        "#,
    )
    .unwrap();
    let mut cfg = config("");
    cfg.frontend.scp.pipelines = vec![crate::config::PipelineConfig {
        ae_title: "SCRIPTED".to_string(),
        script: dir.path().join("hooks.rhai"),
        files: None,
        params: Default::default(),
    }];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

    let (established, wait_established) = mpsc::channel();
    let (go_on, wait_go) = mpsc::channel::<()>();
    let scu = std::thread::spawn(move || {
        let mut scu = scu_cfg(addr.port());
        scu.called_ae_title = "SCRIPTED".to_string();
        let assoc = establish_association_cstore(&scu, &[(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())], None)
            .unwrap();
        established.send(()).unwrap();
        wait_go.recv().unwrap();
        crate::test_support::release_ok(assoc.release());
    });

    tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();
    stop.send(true).unwrap();
    go_on.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("serve returned")
        .unwrap()
        .unwrap();
    tokio::task::spawn_blocking(move || scu.join()).await.unwrap().unwrap();

    // No sleep: whatever was emitted must already be stored.
    let stored: Vec<String> = store_calls.lock().unwrap().iter().map(|c| c.sop_instance_uid.clone()).collect();
    assert_eq!(stored, ["1.2.3.90"]);
}

/// The same after the association is established: dicom-ul's establish()
/// replaces the socket's read timeout, so the idle timeout must be passed
/// to it as an association option.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_with_an_established_silent_association_ends_at_the_idle_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (backend, _) = test_backend(true, vec![], false, vec![]);
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let cfg = config("[frontend.scp]\nidle_timeout_secs = 1\n");
    let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

    let (established, wait_established) = mpsc::channel();
    let (finished, wait_finished) = mpsc::channel::<()>();
    let scu = std::thread::spawn(move || {
        let assoc = establish_association_cstore(
            &scu_cfg(addr.port()),
            &[(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())],
            None,
        )
        .unwrap();
        established.send(()).unwrap();
        // Hold the association open and say nothing until the test is done.
        let _ = wait_finished.recv();
        drop(assoc);
    });

    tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();
    let started = Instant::now();
    stop.send(true).unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(10), server).await;
    finished.send(()).unwrap();
    scu.join().unwrap();
    ended.expect("the idle timeout ended the established association").unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "ended by the 1 s idle timeout, not something slower");
}
