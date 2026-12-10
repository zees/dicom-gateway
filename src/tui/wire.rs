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
//! Conversions between the live [`GatewayState`] and the wire types in
//! [`dicom_gateway::snapshot`].
//!
//! Kept here rather than in the library so the wire types stay free of any
//! dependency on the gateway internals.

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use dicom_gateway::snapshot::{
    ClosedScpAssocDto, ConfigDto, LogLevelDto, LogLineDto, ScpAssocDto, ScpOpDto, Snapshot, TlsCertDto, TransferDto,
    TransferProtocolDto,
};

use super::state::{
    prune_closed, FrontendTlsCertInfo, GatewayConfig, GatewayState, LogLevel, LogLine, ScpAssocEntry, ScpOp,
    TransferEntry, TransferProtocol,
};

// ── Enum mirrors ──────────────────────────────────────────────────────────────

fn op_to_dto(op: &ScpOp) -> ScpOpDto {
    match op {
        ScpOp::Idle => ScpOpDto::Idle,
        ScpOp::CFind => ScpOpDto::CFind,
        ScpOp::CGet => ScpOpDto::CGet,
        ScpOp::CMove => ScpOpDto::CMove,
        ScpOp::CStore => ScpOpDto::CStore,
        ScpOp::CEcho => ScpOpDto::CEcho,
    }
}

fn op_from_dto(op: ScpOpDto) -> ScpOp {
    match op {
        ScpOpDto::Idle => ScpOp::Idle,
        ScpOpDto::CFind => ScpOp::CFind,
        ScpOpDto::CGet => ScpOp::CGet,
        ScpOpDto::CMove => ScpOp::CMove,
        ScpOpDto::CStore => ScpOp::CStore,
        ScpOpDto::CEcho => ScpOp::CEcho,
    }
}

fn level_to_dto(l: LogLevel) -> LogLevelDto {
    match l {
        LogLevel::Trace => LogLevelDto::Trace,
        LogLevel::Debug => LogLevelDto::Debug,
        LogLevel::Info => LogLevelDto::Info,
        LogLevel::Warn => LogLevelDto::Warn,
        LogLevel::Error => LogLevelDto::Error,
    }
}

fn level_from_dto(l: LogLevelDto) -> LogLevel {
    match l {
        LogLevelDto::Trace => LogLevel::Trace,
        LogLevelDto::Debug => LogLevel::Debug,
        LogLevelDto::Info => LogLevel::Info,
        LogLevelDto::Warn => LogLevel::Warn,
        LogLevelDto::Error => LogLevel::Error,
    }
}

fn protocol_to_dto(p: TransferProtocol) -> TransferProtocolDto {
    match p {
        TransferProtocol::Dimse => TransferProtocolDto::Dimse,
        TransferProtocol::DicomWeb => TransferProtocolDto::DicomWeb,
    }
}

fn protocol_from_dto(p: TransferProtocolDto) -> TransferProtocol {
    match p {
        TransferProtocolDto::Dimse => TransferProtocol::Dimse,
        TransferProtocolDto::DicomWeb => TransferProtocol::DicomWeb,
    }
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn from_unix_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

// ── Records ───────────────────────────────────────────────────────────────────

fn transfer_to_dto(e: &TransferEntry) -> TransferDto {
    TransferDto {
        seq: e.seq,
        sop_instance_uid: e.sop_instance_uid.clone(),
        study_instance_uid: e.study_instance_uid.clone(),
        series_instance_uid: e.series_instance_uid.clone(),
        sop_class_uid: e.sop_class_uid.clone(),
        peer_aet: e.peer_aet.clone(),
        peer_addr: e.peer_addr.clone(),
        incoming: e.incoming,
        protocol: protocol_to_dto(e.protocol),
        unix_ms: unix_ms(e.time),
    }
}

fn transfer_from_dto(d: &TransferDto) -> TransferEntry {
    TransferEntry {
        seq: d.seq,
        sop_instance_uid: d.sop_instance_uid.clone(),
        study_instance_uid: d.study_instance_uid.clone(),
        series_instance_uid: d.series_instance_uid.clone(),
        sop_class_uid: d.sop_class_uid.clone(),
        peer_aet: d.peer_aet.clone(),
        peer_addr: d.peer_addr.clone(),
        incoming: d.incoming,
        protocol: protocol_from_dto(d.protocol),
        time: from_unix_ms(d.unix_ms),
    }
}

fn cert_to_dto(c: &FrontendTlsCertInfo) -> TlsCertDto {
    TlsCertDto {
        cert_path: c.cert_path.clone(),
        key_path: c.key_path.clone(),
        subject: c.subject.clone(),
        issuer: c.issuer.clone(),
        serial: c.serial.clone(),
        not_before: c.not_before.clone(),
        not_after: c.not_after.clone(),
        sans: c.sans.clone(),
        parse_error: c.parse_error.clone(),
    }
}

fn cert_from_dto(d: &TlsCertDto) -> FrontendTlsCertInfo {
    FrontendTlsCertInfo {
        cert_path: d.cert_path.clone(),
        key_path: d.key_path.clone(),
        subject: d.subject.clone(),
        issuer: d.issuer.clone(),
        serial: d.serial.clone(),
        not_before: d.not_before.clone(),
        not_after: d.not_after.clone(),
        sans: d.sans.clone(),
        parse_error: d.parse_error.clone(),
    }
}

pub fn config_to_dto(c: &GatewayConfig) -> ConfigDto {
    ConfigDto {
        config_name: c.config_name.clone(),
        dimse_scp: c.dimse_scp.clone(),
        dicomweb_frontend: c.dicomweb_frontend.clone(),
        dicomweb_frontend_path: c.dicomweb_frontend_path.clone(),
        fhir_frontend_path: c.fhir_frontend_path.clone(),
        fhir_remote_endpoint: c.fhir_remote_endpoint.clone(),
        dimse_tls: c.dimse_tls,
        dicomweb_tls: c.dicomweb_tls,
        frontend_tls_cert: c.frontend_tls_cert.as_ref().map(cert_to_dto),
        dimse_scu: c.dimse_scu.clone(),
        dicomweb_backend: c.dicomweb_backend.clone(),
        archive: c.archive.clone(),
        auth_enabled: c.auth_enabled,
        sop_classes_learned: c.sop_classes_learned,
        sop_classes_negotiation: c.sop_classes_negotiation,
    }
}

pub fn config_from_dto(d: &ConfigDto) -> GatewayConfig {
    GatewayConfig {
        config_name: d.config_name.clone(),
        dimse_scp: d.dimse_scp.clone(),
        dicomweb_frontend: d.dicomweb_frontend.clone(),
        dicomweb_frontend_path: d.dicomweb_frontend_path.clone(),
        fhir_frontend_path: d.fhir_frontend_path.clone(),
        fhir_remote_endpoint: d.fhir_remote_endpoint.clone(),
        dimse_tls: d.dimse_tls,
        dicomweb_tls: d.dicomweb_tls,
        frontend_tls_cert: d.frontend_tls_cert.as_ref().map(cert_from_dto),
        dimse_scu: d.dimse_scu.clone(),
        dicomweb_backend: d.dicomweb_backend.clone(),
        archive: d.archive.clone(),
        auth_enabled: d.auth_enabled,
        sop_classes_learned: d.sop_classes_learned,
        sop_classes_negotiation: d.sop_classes_negotiation,
    }
}

// ── Snapshot ──────────────────────────────────────────────────────────────────

/// Capture everything newer than the sequence numbers a client already has.
pub fn capture(state: &GatewayState, since_log_seq: u64, since_xfer_seq: u64) -> Snapshot {
    let now = Instant::now();

    let scp_assocs = {
        let guard = state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|a: &ScpAssocEntry| ScpAssocDto {
                id: a.id,
                peer_addr: a.peer_addr.clone(),
                peer_aet: a.peer_aet.clone(),
                op: op_to_dto(&a.op),
                age_ms: now.saturating_duration_since(a.started).as_millis() as u64,
            })
            .collect()
    };

    let (logs, log_seq) = {
        let guard = state.logs.lock().unwrap_or_else(|e| e.into_inner());
        let highest = guard.back().map(|l| l.seq).unwrap_or(0);
        let lines = guard
            .iter()
            .filter(|l: &&LogLine| l.seq > since_log_seq)
            .map(|l| LogLineDto {
                seq: l.seq,
                level: level_to_dto(l.level),
                message: l.message.clone(),
                unix_ms: unix_ms(l.time),
            })
            .collect();
        (lines, highest)
    };

    // Both queues share one sequence and one cursor, so they are read under
    // both locks: with either one read alone, the other could gain a newer
    // entry in between and move the cursor past an older one not yet seen.
    let incoming_q = state.incoming.lock().unwrap_or_else(|e| e.into_inner());
    let outgoing_q = state.outgoing.lock().unwrap_or_else(|e| e.into_inner());
    let take_transfers = |guard: &std::collections::VecDeque<TransferEntry>| {
        let highest = guard.iter().map(|e| e.seq).max().unwrap_or(0);
        let entries: Vec<TransferDto> = guard
            .iter()
            .filter(|e| e.seq > since_xfer_seq)
            .map(transfer_to_dto)
            .collect();
        (entries, highest)
    };

    let (incoming, in_seq) = take_transfers(&incoming_q);
    let (outgoing, out_seq) = take_transfers(&outgoing_q);
    drop((incoming_q, outgoing_q));

    Snapshot {
        scp_assocs,
        closed_scp_assocs: Vec::new(),
        http_active: state.http_active.load(Ordering::Relaxed),
        scu_active: state.scu_active.load(Ordering::Relaxed),
        dw_backend_active: state.dw_backend_active.load(Ordering::Relaxed),
        archive_active: state.archive_active.load(Ordering::Relaxed),
        logs,
        incoming,
        outgoing,
        log_seq,
        xfer_seq: in_seq.max(out_seq),
    }
}

/// Recently closed inbound associations, newest first. Kept out of
/// [`capture`] so the once-a-second observe poll does not carry them.
pub fn closed_scp_assocs(state: &GatewayState) -> Vec<ClosedScpAssocDto> {
    let now = Instant::now();
    let mut guard = state.closed_scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
    prune_closed(&mut guard, now);
    guard
        .iter()
        .rev()
        .map(|c| ClosedScpAssocDto {
            id: c.id,
            peer_addr: c.peer_addr.clone(),
            peer_aet: c.peer_aet.clone(),
            op: op_to_dto(&c.last_op),
            duration_ms: c.duration.as_millis() as u64,
            closed_ago_ms: now.saturating_duration_since(c.closed).as_millis() as u64,
        })
        .collect()
}

/// Merge a snapshot into a client-side state so the existing renderer can draw it.
pub fn apply(snapshot: &Snapshot, state: &GatewayState) {
    let now = Instant::now();

    {
        let mut guard = state.scp_assocs.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        guard.extend(snapshot.scp_assocs.iter().map(|a| ScpAssocEntry {
            id: a.id,
            peer_addr: a.peer_addr.clone(),
            peer_aet: a.peer_aet.clone(),
            op: op_from_dto(a.op),
            last_op: op_from_dto(a.op),
            ops: 0,
            details: None,
            // Re-anchor against the client's own monotonic clock; the rendered
            // age stays correct across the process boundary.
            started: now
                .checked_sub(Duration::from_millis(a.age_ms))
                .unwrap_or(now),
        }));
    }

    state.http_active.store(snapshot.http_active, Ordering::Relaxed);
    state.scu_active.store(snapshot.scu_active, Ordering::Relaxed);
    state
        .dw_backend_active
        .store(snapshot.dw_backend_active, Ordering::Relaxed);
    state
        .archive_active
        .store(snapshot.archive_active, Ordering::Relaxed);

    for line in &snapshot.logs {
        state.push_log_with_seq(
            line.seq,
            level_from_dto(line.level),
            line.message.clone(),
            from_unix_ms(line.unix_ms),
        );
    }

    for entry in &snapshot.incoming {
        state.push_incoming_with_seq(transfer_from_dto(entry));
    }
    for entry in &snapshot.outgoing {
        state.push_outgoing_with_seq(transfer_from_dto(entry));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::tui::state::CLOSED_ASSOC_RETENTION;

    fn empty_cfg() -> GatewayConfig {
        GatewayConfig {
            config_name: "gateway.toml".into(),
            dimse_scp: Some("GW@0.0.0.0:11112".into()),
            dicomweb_frontend: Some("0.0.0.0:5136".into()),
            dicomweb_frontend_path: Some("/dicomweb".into()),
            fhir_frontend_path: None,
            fhir_remote_endpoint: None,
            sop_classes_learned: false,
            sop_classes_negotiation: false,
            dimse_tls: false,
            dicomweb_tls: false,
            frontend_tls_cert: None,
            dimse_scu: None,
            dicomweb_backend: None,
            archive: Some("/srv/archive".into()),
            auth_enabled: false,
        }
    }

    #[test]
    fn round_trip_preserves_transfers_and_logs() {
        let src = GatewayState::new(empty_cfg());
        src.push_log(LogLevel::Info, "first".into());
        src.push_log(LogLevel::Warn, "second".into());
        src.push_incoming(TransferEntry {
            seq: 1,
            sop_instance_uid: "1.2.3".into(),
            study_instance_uid: "1.2".into(),
            series_instance_uid: "1.2.4".into(),
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".into(),
            peer_aet: "MODALITY".into(),
            peer_addr: "10.0.0.5:1234".into(),
            incoming: true,
            protocol: TransferProtocol::Dimse,
            time: SystemTime::now(),
        });

        let snap = capture(&src, 0, 0);
        let json = serde_json::to_string(&snap).expect("serialize");
        let back: Snapshot = serde_json::from_str(&json).expect("deserialize");

        let dst = GatewayState::new(empty_cfg());
        apply(&back, &dst);

        let logs = dst.logs.lock().unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].message, "first");
        assert_eq!(logs[1].seq, 2);

        let incoming = dst.incoming.lock().unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].sop_instance_uid, "1.2.3");
        assert_eq!(incoming[0].peer_aet, "MODALITY");
    }

    #[test]
    fn deltas_exclude_what_the_client_already_has() {
        let src = GatewayState::new(empty_cfg());
        src.push_log(LogLevel::Info, "one".into());
        src.push_log(LogLevel::Info, "two".into());
        src.push_log(LogLevel::Info, "three".into());

        let snap = capture(&src, 2, 0);
        assert_eq!(snap.logs.len(), 1);
        assert_eq!(snap.logs[0].message, "three");
        assert_eq!(snap.log_seq, 3);
    }

    /// A client following the cursors sees every transfer and log line, however
    /// the threads recording them interleave with its snapshots.
    #[test]
    fn a_cursor_never_passes_an_entry_recorded_concurrently() {
        const THREADS: usize = 8;
        const EACH: usize = 20;

        let src = Arc::new(GatewayState::new(empty_cfg()));
        let entry = |incoming: bool| TransferEntry {
            seq: 0,
            sop_instance_uid: "1.2.3".into(),
            study_instance_uid: String::new(),
            series_instance_uid: String::new(),
            sop_class_uid: String::new(),
            peer_aet: String::new(),
            peer_addr: String::new(),
            incoming,
            protocol: TransferProtocol::Dimse,
            time: SystemTime::now(),
        };
        let writers: Vec<_> = (0..THREADS)
            .map(|t| {
                let src = Arc::clone(&src);
                std::thread::spawn(move || {
                    for _ in 0..EACH {
                        if t % 2 == 0 { src.push_incoming(entry(true)) } else { src.push_outgoing(entry(false)) }
                        src.push_log(LogLevel::Info, String::new());
                    }
                })
            })
            .collect();

        let (mut xfer_seq, mut log_seq, mut transfers, mut logs) = (0, 0, 0, 0);
        let mut poll = || {
            let snap = capture(&src, log_seq, xfer_seq);
            transfers += snap.incoming.len() + snap.outgoing.len();
            logs += snap.logs.len();
            (xfer_seq, log_seq) = (snap.xfer_seq, snap.log_seq);
        };
        while writers.iter().any(|w| !w.is_finished()) {
            poll();
        }
        for w in writers {
            w.join().unwrap();
        }
        poll();

        assert_eq!(transfers, THREADS * EACH, "every transfer reaches the client");
        assert_eq!(logs, THREADS * EACH, "every log line reaches the client");
    }

    #[test]
    fn association_age_survives_the_process_boundary() {
        let src = GatewayState::new(empty_cfg());
        {
            let mut g = src.scp_assocs.lock().unwrap();
            g.push(ScpAssocEntry {
                id: 7,
                peer_addr: "10.0.0.9:104".into(),
                peer_aet: "PACS".into(),
                op: ScpOp::CFind,
                last_op: ScpOp::CFind,
                ops: 1,
                details: None,
                started: Instant::now() - Duration::from_secs(30),
            });
        }

        let snap = capture(&src, 0, 0);
        assert!(snap.scp_assocs[0].age_ms >= 30_000);

        let dst = GatewayState::new(empty_cfg());
        apply(&snap, &dst);

        let g = dst.scp_assocs.lock().unwrap();
        let age = Instant::now().saturating_duration_since(g[0].started);
        assert!(age >= Duration::from_secs(30), "age was {age:?}");
        assert_eq!(g[0].peer_aet, "PACS");
    }

    #[test]
    fn closed_associations_stay_listed_until_retention_ends() {
        let state = GatewayState::new(empty_cfg());
        {
            let guard = state.register_scp_assoc("10.0.0.9:104".into());
            guard.set_aet("PACS");
            guard.set_op(ScpOp::CFind);
            guard.set_op(ScpOp::Idle);
        }

        assert!(state.scp_assocs.lock().unwrap().is_empty());
        let closed = closed_scp_assocs(&state);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].peer_aet, "PACS");
        assert!(matches!(closed[0].op, ScpOpDto::CFind));

        // On Windows an Instant counts from boot: a CI runner up for less than
        // the retention cannot go back that far, and `-` would panic.
        let Some(expired) =
            Instant::now().checked_sub(CLOSED_ASSOC_RETENTION + Duration::from_secs(1))
        else {
            eprintln!("skipping the expiry check: the machine booted too recently");
            return;
        };
        state.closed_scp_assocs.lock().unwrap()[0].closed = expired;
        assert!(closed_scp_assocs(&state).is_empty());
        assert!(capture(&state, 0, 0).closed_scp_assocs.is_empty());
    }

    #[test]
    fn config_round_trips() {
        let dto = config_to_dto(&empty_cfg());
        let json = serde_json::to_string(&dto).unwrap();
        let back: ConfigDto = serde_json::from_str(&json).unwrap();
        let cfg = config_from_dto(&back);
        assert_eq!(cfg.config_name, "gateway.toml");
        assert_eq!(cfg.dimse_scp.as_deref(), Some("GW@0.0.0.0:11112"));
        assert_eq!(cfg.archive.as_deref(), Some("/srv/archive"));
    }
}
