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
//! Record Audit Event [ITI-20] received: other systems' audit messages into
//! the repository (plan 44 part B).
//!
//! Two listeners, each optional: syslog over TLS (RFC 5425, octet-counted
//! frames, client certificate required) and over UDP (RFC 5426, one message
//! per datagram). Every message is stored as received, whatever it is, with
//! the sender's address and certificate subject as its origin; the ARR does
//! not trust the `AuditSourceID` inside a message to say who sent it.
//!
//! One writer task stores what the listeners hand it, in batches, and passes
//! each message on unchanged to the remote ARR when `[atna.audit]` is set.
//! A TLS sender waits while the writer is behind, so TCP slows it down; a UDP
//! datagram that finds the queue full is dropped and counted.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufRead, AsyncReadExt, BufReader};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{debug, error, info, warn};

use super::store::{AuditRepo, Incoming, Transport};
use crate::audit::context::AuditContext;
use crate::audit::event::{Actor, AlertKind, AlertSubject, AuditEvent, EventKind, Outcome};
use crate::audit::sender::Forwarder;
use crate::config::{Config, FrontendClientAuthMode, IpNetwork};

/// Messages queued between the listeners and the writer.
const QUEUE: usize = 1024;
const MAX_BATCH: usize = 500;
/// Concurrent TLS senders; further connections are closed at once.
const MAX_CONNECTIONS: usize = 256;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest frame length field RFC 5425 senders write: far more than any
/// message, few enough that a stream of digits is caught quickly.
const MAX_LEN_DIGITS: usize = 10;
const UDP_BUFFER: usize = 65_536;
/// How long shutdown waits for the queue to be stored.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Sources the status keeps; the least recently seen goes first.
const MAX_SOURCES: usize = 1024;
static RECEIVER_VERSIONS: [&rustls::SupportedProtocolVersion; 2] = [&rustls::version::TLS13, &rustls::version::TLS12];

/// What the Audit page shows about receiving.
pub struct ReceiverStatus {
    /// Configured, then the bound address once listening.
    listen_tls: Mutex<Option<SocketAddr>>,
    listen_udp: Mutex<Option<SocketAddr>>,
    sources: Mutex<HashMap<String, Source>>,
    /// UDP datagrams dropped because the queue was full, since the start.
    dropped: AtomicU64,
    /// ... and not yet recorded as an alert.
    unreported: AtomicU64,
    /// Connections and datagrams from outside `allowed_networks`.
    refused: AtomicU64,
}

#[derive(Default)]
struct Source {
    subject: Option<String>,
    transport: &'static str,
    total: u64,
    parse_errors: u64,
    dropped: u64,
    last_seen: i64,
    /// Records per minute, oldest first, for the last hour.
    minutes: VecDeque<(i64, u32)>,
}

#[derive(Debug, Serialize)]
pub struct ReceiverReport {
    pub listen_tls: Option<String>,
    pub listen_udp: Option<String>,
    pub dropped_udp: u64,
    pub refused: u64,
    pub sources: Vec<SourceReport>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SourceReport {
    /// The sender's address.
    pub source: String,
    pub subject: Option<String>,
    pub transport: String,
    pub last_hour: u64,
    pub total: u64,
    pub parse_errors: u64,
    pub dropped: u64,
    /// ms since the epoch.
    pub last_seen: i64,
}

const MINUTE_MS: i64 = 60_000;

impl ReceiverStatus {
    /// For `[atna.repository]` when it listens; `None` otherwise.
    pub fn for_config(config: &Config) -> Result<Option<Arc<Self>>> {
        let Some(repo) = config.audit_repository().filter(|r| r.receives()) else { return Ok(None) };
        Ok(Some(Arc::new(Self::new(repo.listen_tls_addr()?, repo.listen_udp_addr()?))))
    }

    fn new(listen_tls: Option<SocketAddr>, listen_udp: Option<SocketAddr>) -> Self {
        ReceiverStatus {
            listen_tls: Mutex::new(listen_tls),
            listen_udp: Mutex::new(listen_udp),
            sources: Mutex::new(HashMap::new()),
            dropped: AtomicU64::new(0),
            unreported: AtomicU64::new(0),
            refused: AtomicU64::new(0),
        }
    }

    /// Where the TLS listener listens; the bound port once started.
    pub fn tls_addr(&self) -> Option<SocketAddr> {
        *self.listen_tls.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn udp_addr(&self) -> Option<SocketAddr> {
        *self.listen_udp.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bound(slot: &Mutex<Option<SocketAddr>>, addr: std::io::Result<SocketAddr>) {
        if let Ok(addr) = addr {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
        }
    }

    fn sources(&self) -> std::sync::MutexGuard<'_, HashMap<String, Source>> {
        self.sources.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn source<'a>(map: &'a mut HashMap<String, Source>, ip: &str) -> &'a mut Source {
        if !map.contains_key(ip) && map.len() >= MAX_SOURCES
            && let Some(oldest) = map.iter().min_by_key(|(_, s)| s.last_seen).map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.entry(ip.to_string()).or_default()
    }

    fn stored(&self, ip: &str, subject: Option<&str>, transport: Transport, parsed: bool, now: i64) {
        let mut map = self.sources();
        let s = Self::source(&mut map, ip);
        s.total += 1;
        if !parsed {
            s.parse_errors += 1;
        }
        s.last_seen = now;
        s.transport = transport.as_str();
        if subject.is_some() {
            s.subject = subject.map(str::to_string);
        }
        let minute = now / MINUTE_MS;
        match s.minutes.back_mut() {
            Some((m, n)) if *m == minute => *n += 1,
            _ => s.minutes.push_back((minute, 1)),
        }
        while s.minutes.front().is_some_and(|(m, _)| *m <= minute - 60) {
            s.minutes.pop_front();
        }
    }

    fn dropped_from(&self, ip: &str) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        self.unreported.fetch_add(1, Ordering::Relaxed);
        let mut map = self.sources();
        let s = Self::source(&mut map, ip);
        s.dropped += 1;
        s.transport = Transport::Udp.as_str();
    }

    pub fn report(&self) -> ReceiverReport {
        let now = chrono::Utc::now().timestamp_millis() / MINUTE_MS;
        let mut sources: Vec<SourceReport> = self
            .sources()
            .iter()
            .map(|(ip, s)| SourceReport {
                source: ip.clone(),
                subject: s.subject.clone(),
                transport: s.transport.to_string(),
                last_hour: s.minutes.iter().filter(|(m, _)| *m > now - 60).map(|(_, n)| u64::from(*n)).sum(),
                total: s.total,
                parse_errors: s.parse_errors,
                dropped: s.dropped,
                last_seen: s.last_seen,
            })
            .collect();
        sources.sort_by_key(|s| std::cmp::Reverse(s.last_seen));
        ReceiverReport {
            listen_tls: self.tls_addr().map(|a| a.to_string()),
            listen_udp: self.udp_addr().map(|a| a.to_string()),
            dropped_udp: self.dropped.load(Ordering::Relaxed),
            refused: self.refused.load(Ordering::Relaxed),
            sources,
        }
    }
}

/// The running listeners and writer.
pub struct Receiving {
    stop: watch::Sender<bool>,
    listeners: Vec<JoinHandle<()>>,
    writer: JoinHandle<()>,
}

/// What every listener task shares.
struct Shared {
    tx: mpsc::Sender<Incoming>,
    allowed: Vec<IpNetwork>,
    status: Arc<ReceiverStatus>,
    audit: Arc<AuditContext>,
    max_message: usize,
}

impl Shared {
    fn allows(&self, ip: IpAddr) -> bool {
        self.allowed.is_empty() || self.allowed.iter().any(|n| n.contains(ip))
    }

    /// A sender outside `allowed_networks`: counted, and alerted at most once
    /// a minute per address.
    fn refuse(&self, ip: IpAddr, transport: &str) {
        self.status.refused.fetch_add(1, Ordering::Relaxed);
        let peer = ip.to_string();
        debug!(peer = %peer, transport, "Audit message sender outside allowed_networks refused");
        self.audit.peer_alert(
            AlertKind::UseOfRestrictedFunction,
            &peer,
            Actor::http_client(peer.clone(), None),
            format!("audit message over {transport} refused: the sender is not in [atna.repository] allowed_networks"),
        );
    }
}

/// Bind the configured listeners and start receiving. Fails when a listener
/// cannot be bound or its TLS cannot be built: an instance configured as an
/// ARR does not run without its receiver.
pub async fn start(
    config: &Config,
    status: Arc<ReceiverStatus>,
    repo: Arc<AuditRepo>,
    forwarder: Option<Arc<Forwarder>>,
    audit: Arc<AuditContext>,
) -> Result<Receiving> {
    let repo_cfg = config.audit_repository().expect("a receiver needs the repository");
    let (tx, rx) = mpsc::channel(QUEUE);
    let shared = Arc::new(Shared {
        tx,
        allowed: repo_cfg.networks()?,
        status: Arc::clone(&status),
        audit: Arc::clone(&audit),
        max_message: repo_cfg.max_message,
    });
    let (stop, stop_rx) = watch::channel(false);
    let mut listeners = Vec::new();

    if let Some(addr) = status.tls_addr() {
        let fe = &config.frontend;
        let (cert, key) = fe.tls_cert.as_deref().zip(fe.tls_key.as_deref()).context("[atna.repository] listen_tls needs [frontend] tls_cert and tls_key")?;
        let tls = crate::frontend_tls::build_server_tls(
            cert,
            key,
            &RECEIVER_VERSIONS,
            FrontendClientAuthMode::Required,
            fe.tls_client_ca.as_deref(),
            fe.tls_crl.as_deref(),
        )
        .context("[atna.repository] listen_tls")?;
        let listener = TcpListener::bind(addr).await.with_context(|| format!("Cannot listen for audit messages on {addr} (TLS)"))?;
        ReceiverStatus::bound(&status.listen_tls, listener.local_addr());
        info!(addr = %listener.local_addr().unwrap_or(addr), "Receiving audit messages over TLS (RFC 5425)");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        listeners.push(tokio::spawn(serve_tls(listener, acceptor, Arc::clone(&shared), stop_rx.clone())));
    }
    if let Some(addr) = status.udp_addr() {
        let socket = UdpSocket::bind(addr).await.with_context(|| format!("Cannot listen for audit messages on {addr} (UDP)"))?;
        ReceiverStatus::bound(&status.listen_udp, socket.local_addr());
        warn!(addr = %socket.local_addr().unwrap_or(addr), "Receiving audit messages over UDP (RFC 5426): neither encrypted nor authenticated");
        listeners.push(tokio::spawn(serve_udp(socket, Arc::clone(&shared), stop_rx.clone())));
    }
    drop(shared);

    let forward = match forwarder {
        Some(forwarder) => Some(Forward { arr: arr_addresses(config).await, forwarder }),
        None => None,
    };
    let writer = tokio::spawn(write(rx, repo, forward, status, audit));
    Ok(Receiving { stop, listeners, writer })
}

impl Receiving {
    /// Stop listening, close the connections, and store what is queued.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        for listener in self.listeners {
            let _ = listener.await;
        }
        if tokio::time::timeout(DRAIN_TIMEOUT, self.writer).await.is_err() {
            warn!("Received audit messages still queued at shutdown were not stored");
        }
    }
}

/// The remote ARR's addresses, so a message that came from there is not
/// sent back to it.
async fn arr_addresses(config: &Config) -> Vec<IpAddr> {
    let Some(sender) = config.audit_sender() else { return Vec::new() };
    match tokio::net::lookup_host((sender.host.trim(), sender.port())).await {
        Ok(addrs) => addrs.map(|a| a.ip().to_canonical()).collect(),
        Err(e) => {
            warn!(host = %sender.host, error = %e, "Cannot resolve the Audit Record Repository; messages it sends here would be forwarded back");
            Vec::new()
        }
    }
}

fn origin(peer: SocketAddr) -> (String, String) {
    let ip = peer.ip().to_canonical();
    (SocketAddr::new(ip, peer.port()).to_string(), ip.to_string())
}

// ── TLS ───────────────────────────────────────────────────────────────────────

async fn serve_tls(listener: TcpListener, acceptor: tokio_rustls::TlsAcceptor, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut connections = JoinSet::new();
    loop {
        let (tcp, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(a) => a,
                Err(e) => {
                    warn!(error = %e, "Accepting an audit message connection failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stop.changed() => break,
        };
        while connections.try_join_next().is_some() {}
        if !shared.allows(peer.ip().to_canonical()) {
            shared.refuse(peer.ip().to_canonical(), "TLS");
            continue;
        }
        let Ok(slot) = Arc::clone(&slots).try_acquire_owned() else {
            warn!(peer = %peer, limit = MAX_CONNECTIONS, "Too many audit message senders; connection closed");
            continue;
        };
        let acceptor = acceptor.clone();
        let shared = Arc::clone(&shared);
        connections.spawn(async move {
            let _slot = slot;
            connection(tcp, peer, acceptor, &shared).await;
        });
    }
    // Shutting down: whatever is mid-frame now is lost, as with any syslog
    // receiver that stops.
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

async fn connection(tcp: tokio::net::TcpStream, peer: SocketAddr, acceptor: tokio_rustls::TlsAcceptor, shared: &Shared) {
    let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            debug!(peer = %peer, error = %e, "Audit message sender refused at the TLS handshake");
            crate::frontend_tls::audit_handshake_failure(Some(&shared.audit), Some(peer.ip().to_canonical()), &e);
            return;
        }
        Err(_) => {
            debug!(peer = %peer, "Audit message sender did not finish the TLS handshake");
            return;
        }
    };
    let subject = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .and_then(|leaf| dicom_gateway::pki::subject(leaf));
    let (origin, ip) = origin(peer);
    debug!(peer = %origin, subject = ?subject, "Audit message sender connected");
    let mut reader = BufReader::new(stream);
    loop {
        let frame = match read_frame(&mut reader, shared.max_message).await {
            Ok(frame) => frame,
            Err(e) => {
                debug!(peer = %origin, error = %e, "Audit message connection failed");
                return;
            }
        };
        let (raw, last) = match frame {
            Frame::Closed => return,
            Frame::Message(raw) => (raw, false),
            Frame::Cut(raw) => {
                warn!(peer = %origin, bytes = raw.len(), "Audit message sender closed the connection inside a message; stored as far as it came");
                (raw, true)
            }
            Frame::Malformed { read, reason } => {
                warn!(peer = %origin, reason = %reason, "Audit message sender broke RFC 5425 framing; connection closed");
                shared.audit.peer_alert(
                    AlertKind::UseOfRestrictedFunction,
                    &ip,
                    Actor::http_client(ip.clone(), subject.clone()),
                    format!("audit message connection closed: {reason}"),
                );
                (read, true)
            }
        };
        let incoming = Incoming {
            received_at: chrono::Utc::now().timestamp_millis(),
            origin: origin.clone(),
            origin_subject: subject.clone(),
            transport: Transport::Tls,
            raw,
        };
        // Waits while the writer is behind: back-pressure onto the sender.
        if shared.tx.send(incoming).await.is_err() || last {
            return;
        }
    }
}

/// One RFC 5425 frame: `MSG-LEN SP SYSLOG-MSG`.
#[derive(Debug, PartialEq, Eq)]
enum Frame {
    /// A whole message; one longer than `max_message` is cut to one byte
    /// more, so the store flags it truncated.
    Message(Vec<u8>),
    /// The connection closed between frames.
    Closed,
    /// The connection closed inside a message: what arrived of it.
    Cut(Vec<u8>),
    /// Not a frame header: the bytes read, and why.
    Malformed { read: Vec<u8>, reason: String },
}

async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R, max_message: usize) -> std::io::Result<Frame> {
    let mut digits = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        if reader.read(&mut byte).await? == 0 {
            return Ok(if digits.is_empty() {
                Frame::Closed
            } else {
                Frame::Malformed { read: digits, reason: "the connection closed inside a frame header".into() }
            });
        }
        match byte[0] {
            b' ' if !digits.is_empty() => break,
            b'1'..=b'9' if digits.len() < MAX_LEN_DIGITS => digits.push(byte[0]),
            b'0' if !digits.is_empty() && digits.len() < MAX_LEN_DIGITS => digits.push(byte[0]),
            other => {
                digits.push(other);
                return Ok(Frame::Malformed {
                    read: digits,
                    reason: "not an RFC 5425 frame: a message must start with its length in octets".into(),
                });
            }
        }
    }
    let len: u64 = std::str::from_utf8(&digits).ok().and_then(|d| d.parse().ok()).expect("only digits");
    let keep = len.min(max_message as u64 + 1);
    let mut raw = Vec::with_capacity(keep as usize);
    (&mut *reader).take(keep).read_to_end(&mut raw).await?;
    if (raw.len() as u64) < keep {
        return Ok(Frame::Cut(raw));
    }
    // The rest of an oversized message is read and discarded.
    let rest = len - keep;
    if rest > 0 && tokio::io::copy(&mut (&mut *reader).take(rest), &mut tokio::io::sink()).await? < rest {
        return Ok(Frame::Cut(raw));
    }
    Ok(Frame::Message(raw))
}

// ── UDP ───────────────────────────────────────────────────────────────────────

async fn serve_udp(socket: UdpSocket, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let mut buf = vec![0u8; UDP_BUFFER];
    loop {
        let (n, peer) = tokio::select! {
            received = socket.recv_from(&mut buf) => match received {
                Ok(r) => r,
                // On Windows an ICMP port unreachable surfaces here; it says
                // nothing about the next datagram.
                Err(e) => {
                    debug!(error = %e, "Receiving an audit datagram failed");
                    continue;
                }
            },
            _ = stop.changed() => break,
        };
        let ip = peer.ip().to_canonical();
        if !shared.allows(ip) {
            shared.refuse(ip, "UDP");
            continue;
        }
        let (origin, ip) = origin(peer);
        let incoming = Incoming {
            received_at: chrono::Utc::now().timestamp_millis(),
            origin,
            origin_subject: None,
            transport: Transport::Udp,
            raw: buf[..n].to_vec(),
        };
        match shared.tx.try_send(incoming) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => shared.status.dropped_from(&ip),
            Err(mpsc::error::TrySendError::Closed(_)) => break,
        }
    }
}

// ── Writer ────────────────────────────────────────────────────────────────────

struct Forward {
    forwarder: Arc<Forwarder>,
    /// Messages from these addresses are not sent back to them.
    arr: Vec<IpAddr>,
}

impl Forward {
    fn loops_back(&self, origin: &str) -> bool {
        origin.parse::<SocketAddr>().is_ok_and(|a| self.arr.contains(&a.ip()))
    }
}

async fn write(
    mut rx: mpsc::Receiver<Incoming>,
    repo: Arc<AuditRepo>,
    forward: Option<Forward>,
    status: Arc<ReceiverStatus>,
    audit: Arc<AuditContext>,
) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH {
            match rx.try_recv() {
                Ok(m) => batch.push(m),
                Err(_) => break,
            }
        }
        let n = batch.len();
        if let Some(forward) = &forward {
            let messages: Vec<Vec<u8>> =
                batch.iter().filter(|m| !forward.loops_back(&m.origin)).map(|m| m.raw.clone()).collect();
            if !messages.is_empty() {
                let spool = Arc::clone(&forward.forwarder.spool);
                match tokio::task::spawn_blocking(move || spool.append(&messages)).await {
                    Ok(Ok(())) => forward.forwarder.wake.notify_one(),
                    Ok(Err(e)) => error!(count = n, error = %format!("{e:#}"), "Received audit messages could not be spooled for forwarding"),
                    Err(e) => error!(error = %e, "Audit spool task failed"),
                }
            }
        }
        let sources: Vec<(String, Option<String>, Transport, i64)> = batch
            .iter()
            .map(|m| {
                let ip = m.origin.parse::<SocketAddr>().map(|a| a.ip().to_string()).unwrap_or_else(|_| m.origin.clone());
                (ip, m.origin_subject.clone(), m.transport, m.received_at)
            })
            .collect();
        let storing = Arc::clone(&repo);
        match tokio::task::spawn_blocking(move || storing.insert_reporting(batch)).await {
            Ok(Ok(stored)) => {
                for (s, (ip, subject, transport, at)) in stored.iter().zip(&sources) {
                    status.stored(ip, subject.as_deref(), *transport, s.parsed, *at);
                }
                debug!(count = n, "Received audit messages stored");
            }
            Ok(Err(e)) => error!(count = n, error = %format!("{e:#}"), "Received audit messages could not be stored"),
            Err(e) => error!(count = n, error = %e, "Audit receiver writer task failed"),
        }
        let lost = status.unreported.swap(0, Ordering::Relaxed);
        if lost > 0 {
            warn!(lost, "Audit receiver queue was full; UDP messages were dropped");
            audit.sink.emit(AuditEvent::now(EventKind::SecurityAlert {
                kind: AlertKind::AuditRecordingStopped,
                outcome: Outcome::MinorFailure,
                reporter: audit.gateway.clone(),
                performer: None,
                subject: AlertSubject::Uri("audit-receiver-udp".into()),
                detail: format!("{lost} received audit messages dropped: the receiver queue was full"),
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn frames(input: &[u8], max: usize) -> Vec<Frame> {
        let mut reader = BufReader::new(input);
        let mut out = Vec::new();
        loop {
            let frame = read_frame(&mut reader, max).await.unwrap();
            let end = !matches!(frame, Frame::Message(_));
            out.push(frame);
            if end {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn frames_are_read_by_their_octet_count() {
        // "zwei ü" is 7 octets, 6 characters.
        let got = frames(b"5 <1>1a7 zwei \xc3\xbc", 1024).await;
        assert_eq!(got, [Frame::Message(b"<1>1a".to_vec()), Frame::Message("zwei ü".as_bytes().to_vec()), Frame::Closed]);
    }

    #[tokio::test]
    async fn an_oversized_frame_is_cut_and_the_next_one_still_read() {
        // Frames follow each other directly, with no separator.
        let got = frames(b"10 01234567892 ok", 4).await;
        assert_eq!(got, [Frame::Message(b"01234".to_vec()), Frame::Message(b"ok".to_vec()), Frame::Closed]);
    }

    #[tokio::test]
    async fn a_broken_header_or_message_ends_the_connection() {
        let got = frames(b"<85>1 not framed", 1024).await;
        assert!(matches!(&got[..], [Frame::Malformed { read, .. }] if read == b"<"), "{got:?}");
        let got = frames(b"012 leading zero", 1024).await;
        assert!(matches!(&got[..], [Frame::Malformed { .. }]), "{got:?}");
        let got = frames(b"12345678901 too long", 1024).await;
        assert!(matches!(&got[..], [Frame::Malformed { .. }]), "{got:?}");
        assert_eq!(frames(b"10 short", 1024).await, [Frame::Cut(b"short".to_vec())]);
        assert!(matches!(&frames(b"12", 1024).await[..], [Frame::Malformed { .. }]));
    }

    // ── End to end ──────────────────────────────────────────────────────────

    use crate::audit::event::{AppAction, AuditSink};
    use crate::audit::sender::{self, Target};
    use crate::audit::spool::Spool;
    use std::path::{Path, PathBuf};

    /// A site CA, a client certificate it issued (`CN=pacs`), and the
    /// receiver's own self-signed certificate for `localhost`.
    struct Pki {
        dir: tempfile::TempDir,
        ca: PathBuf,
        server_cert: PathBuf,
        server_key: PathBuf,
        client_cert: PathBuf,
        client_key: PathBuf,
    }

    fn pki() -> Pki {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair};
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: String| {
            let p = dir.path().join(name);
            std::fs::write(&p, contents).unwrap();
            p
        };
        let mut ca = CertificateParams::new(vec![]).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.distinguished_name.push(DnType::CommonName, "site ca");
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        let client_key = KeyPair::generate().unwrap();
        let mut client = CertificateParams::new(vec![]).unwrap();
        client.distinguished_name.push(DnType::CommonName, "pacs");
        client.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client = client.signed_by(&client_key, &ca).unwrap();
        let server_key = KeyPair::generate().unwrap();
        let server = CertificateParams::new(vec!["localhost".to_string()]).unwrap().self_signed(&server_key).unwrap();
        Pki {
            ca: write("ca.pem", ca.pem()),
            server_cert: write("arr.pem", server.pem()),
            server_key: write("arr.key", server_key.serialize_pem()),
            client_cert: write("pacs.pem", client.pem()),
            client_key: write("pacs.key", client_key.serialize_pem()),
            dir,
        }
    }

    fn receiver_config(pki: &Pki, repository: &str, extra: &str) -> Config {
        toml::from_str(&format!(
            "[frontend]\ntls_cert = '{}'\ntls_key = '{}'\ntls_client_ca = '{}'\n\
             [atna.repository]\ndb = '{}'\n{repository}\n{extra}",
            pki.server_cert.display(),
            pki.server_key.display(),
            pki.ca.display(),
            pki.dir.path().join("audit.db").display(),
        ))
        .unwrap()
    }

    struct Running {
        receiving: Receiving,
        status: Arc<ReceiverStatus>,
        repo: Arc<AuditRepo>,
        alerts: mpsc::Receiver<AuditEvent>,
    }

    async fn run(cfg: &Config, forward: Option<Arc<Forwarder>>) -> Running {
        let db = cfg.audit_repository().unwrap().db.clone().unwrap();
        let repo = Arc::new(AuditRepo::open(&db, 65536).unwrap());
        let (sink, alerts) = AuditSink::channel(64);
        let ctx = Arc::new(AuditContext::new(sink, Actor::process("gateway".into())));
        let status = ReceiverStatus::for_config(cfg).unwrap().expect("listening");
        let receiving = start(cfg, Arc::clone(&status), Arc::clone(&repo), forward, ctx).await.unwrap();
        Running { receiving, status, repo, alerts }
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    async fn alert(alerts: &mut mpsc::Receiver<AuditEvent>) -> (AlertKind, String) {
        let event = tokio::time::timeout(Duration::from_secs(10), alerts.recv()).await.expect("an alert").unwrap();
        match event.kind {
            EventKind::SecurityAlert { kind, detail, .. } => (kind, detail),
            other => panic!("not an alert: {other:?}"),
        }
    }

    /// An Application Start as the gateway itself would send it.
    fn audit_message(cfg: &Config) -> Vec<u8> {
        use crate::audit::encode::{syslog_message, to_xml};
        let id = crate::audit::runtime::Identity::from_config(cfg);
        let event = AuditEvent::now(EventKind::ApplicationActivity { action: AppAction::Start, application: id.application.clone(), launcher: None });
        syslog_message(&id.header, &event.time, &to_xml(&event, &id.source))
    }

    /// ITI-20 between two gateways: this instance's own sender, configured as
    /// any site would, delivers over mutual TLS; the record names the sender
    /// by address and certificate, not by what the message says.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_gateways_own_sender_delivers_over_mutual_tls() {
        let pki = pki();
        let cfg = receiver_config(&pki, "listen_tls = \"127.0.0.1:0\"", "");
        let mut arr = run(&cfg, None).await;
        let port = arr.status.tls_addr().unwrap().port();
        assert_ne!(port, 0, "the bound port is reported");

        let sender_cfg: Config = toml::from_str(&format!(
            "[atna.audit]\nhost = \"localhost\"\nport = {port}\ntls_ca_cert = '{}'\ntls_client_cert = '{}'\ntls_client_key = '{}'\n",
            pki.server_cert.display(),
            pki.client_cert.display(),
            pki.client_key.display(),
        ))
        .unwrap();
        let spool_dir = tempfile::tempdir().unwrap();
        let spool = Arc::new(Spool::open(spool_dir.path(), 1 << 20).unwrap());
        spool.append(&[audit_message(&sender_cfg), b"<13>1 2026-11-06T10:00:00Z host app - - - not an audit message".to_vec()]).unwrap();
        let target = Target::from_config(&sender_cfg, sender_cfg.audit_sender().unwrap()).unwrap();
        let (drain, drain_rx) = watch::channel(false);
        let sending = tokio::spawn(sender::run(target, Arc::clone(&spool), Arc::new(tokio::sync::Notify::new()), Default::default(), drain_rx));

        until("both messages stored", || arr.repo.head_seq().unwrap() == Some(2)).await;
        let first = arr.repo.get(1).unwrap().unwrap();
        assert_eq!(first.summary.transport, "tls");
        assert!(first.summary.origin.starts_with("127.0.0.1:"), "{}", first.summary.origin);
        assert!(first.origin_subject.as_deref().is_some_and(|s| s.contains("CN=pacs")), "{:?}", first.origin_subject);
        assert_eq!(first.summary.event_id.as_deref(), Some("110100^DCM"));
        let second = arr.repo.get(2).unwrap().unwrap();
        assert_eq!((second.summary.format.as_str(), second.summary.parse_error.as_deref()), ("other", None), "stored, not refused");

        let report = arr.status.report();
        assert_eq!(report.sources.len(), 1);
        assert_eq!((report.sources[0].source.as_str(), report.sources[0].total), ("127.0.0.1", 2));
        assert!(arr.alerts.try_recv().is_err(), "no alert for a well-behaved sender");

        drain.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), sending).await.unwrap().unwrap();
        arr.receiving.stop().await;
        assert_eq!(arr.repo.verify(None).unwrap().broken, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_sender_without_a_certificate_is_refused_and_alerted() {
        let pki = pki();
        let cfg = receiver_config(&pki, "listen_tls = \"127.0.0.1:0\"", "");
        let mut arr = run(&cfg, None).await;
        let addr = arr.status.tls_addr().unwrap();

        let mut roots = rustls::RootCertStore::empty();
        let pem = std::fs::read(&pki.server_cert).unwrap();
        for cert in rustls_pemfile::certs(&mut pem.as_slice()) {
            roots.add(cert.unwrap()).unwrap();
        }
        let client = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client)).connect(name, tcp).await;
        if let Ok(stream) = tls.as_mut() {
            use tokio::io::AsyncWriteExt;
            let _ = stream.write_all(b"5 hello").await;
        }

        let (kind, detail) = alert(&mut arr.alerts).await;
        assert_eq!(kind, AlertKind::NodeAuthentication, "{detail}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(arr.repo.head_seq().unwrap(), None, "nothing stored");
        drop(tls);
        arr.receiving.stop().await;
    }

    async fn send_udp(to: SocketAddr, message: &[u8]) {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket.send_to(message, to).await.unwrap();
    }

    fn forwarder(cfg: &Config, spool_dir: &Path) -> Arc<Forwarder> {
        let sender = cfg.audit_sender().unwrap();
        let spool = Arc::new(Spool::open(spool_dir, 1 << 20).unwrap());
        Arc::new(Forwarder::new(spool, &Target::from_config(cfg, sender).unwrap()))
    }

    /// UDP: a sender outside `allowed_networks` is refused; one inside is
    /// stored and forwarded unchanged, unless it is the ARR forwarded to.
    #[tokio::test(flavor = "multi_thread")]
    async fn udp_messages_are_filtered_stored_and_forwarded_without_loops() {
        let pki = pki();
        let message = b"<85>1 2026-11-06T10:00:00Z modality app - IHE+RFC-3881 - <AuditMessage/>";

        let cfg = receiver_config(&pki, "listen_udp = \"127.0.0.1:0\"\nallowed_networks = [\"10.0.0.0/8\"]", "");
        let mut arr = run(&cfg, None).await;
        send_udp(arr.status.udp_addr().unwrap(), message).await;
        let (kind, detail) = alert(&mut arr.alerts).await;
        assert_eq!(kind, AlertKind::UseOfRestrictedFunction);
        assert!(detail.contains("allowed_networks"), "{detail}");
        assert_eq!((arr.status.report().refused, arr.repo.head_seq().unwrap()), (1, None));
        arr.receiving.stop().await;

        // Forwarded to an ARR elsewhere.
        let spool_dir = tempfile::tempdir().unwrap();
        let cfg = receiver_config(
            &pki,
            "listen_udp = \"127.0.0.1:0\"\nallowed_networks = [\"127.0.0.0/8\"]",
            "[atna.audit]\nhost = \"192.0.2.1\"\ntransport = \"udp\"\n",
        );
        let forward = forwarder(&cfg, spool_dir.path());
        let arr = run(&cfg, Some(Arc::clone(&forward))).await;
        send_udp(arr.status.udp_addr().unwrap(), message).await;
        until("the message stored", || arr.repo.head_seq().unwrap() == Some(1)).await;
        assert_eq!(arr.repo.get(1).unwrap().unwrap().summary.transport, "udp");
        until("the message spooled", || forward.spool.pending() > 0).await;
        let spooled = forward.spool.read(10).unwrap();
        assert_eq!(spooled.len(), 1);
        assert_eq!(spooled[0].message, message, "forwarded unchanged");
        arr.receiving.stop().await;

        // The ARR forwarded to is the sender: stored, not sent back.
        let spool_dir = tempfile::tempdir().unwrap();
        let cfg = receiver_config(
            &pki,
            "listen_udp = \"127.0.0.1:0\"",
            "[atna.audit]\nhost = \"127.0.0.1\"\nport = 9\ntransport = \"udp\"\n",
        );
        std::fs::remove_file(pki.dir.path().join("audit.db")).ok();
        let forward = forwarder(&cfg, spool_dir.path());
        let arr = run(&cfg, Some(Arc::clone(&forward))).await;
        send_udp(arr.status.udp_addr().unwrap(), message).await;
        until("the message stored", || arr.repo.head_seq().unwrap().is_some()).await;
        arr.receiving.stop().await;
        assert_eq!(forward.spool.pending(), 0, "not forwarded back to where it came from");
    }

    #[test]
    fn the_status_counts_per_source_for_the_last_hour() {
        let status = ReceiverStatus::new(None, None);
        let now = chrono::Utc::now().timestamp_millis();
        status.stored("10.0.0.1", Some("CN=pacs"), Transport::Tls, true, now - 2 * 60 * MINUTE_MS);
        status.stored("10.0.0.1", None, Transport::Tls, false, now);
        status.stored("10.0.0.1", None, Transport::Tls, true, now);
        status.dropped_from("10.0.0.2");
        let report = status.report();
        assert_eq!(report.dropped_udp, 1);
        let pacs = report.sources.iter().find(|s| s.source == "10.0.0.1").unwrap();
        assert_eq!((pacs.total, pacs.last_hour, pacs.parse_errors), (3, 2, 1));
        assert_eq!(pacs.subject.as_deref(), Some("CN=pacs"), "kept from the connection that had it");
        assert_eq!(report.sources.iter().find(|s| s.source == "10.0.0.2").unwrap().dropped, 1);
    }
}
