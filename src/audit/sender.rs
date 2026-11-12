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
//! Record Audit Event [ITI-20]: the spool's messages to a remote Audit Record
//! Repository, over syslog TLS (RFC 5425) or UDP (RFC 5426).
//!
//! One task reads a batch from the spool, writes it and commits it. Syslog has
//! no acknowledgement, so "the ARR has it" means the write succeeded; a
//! connection that broke after that may have lost what was in flight, which
//! is why a connection the ARR has closed is replaced *before* a batch goes
//! out on it. A failure leaves the batch in the spool for the next connection.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use rustls::pki_types::ServerName;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Notify, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::{debug, info, warn};

use super::encode::octet_counted;
use super::spool::Spool;
use crate::backend::tls::build_pinned_rustls_client_config;
use crate::config::{AuditSenderConfig, AuditTransport, Config};

/// Messages written per spool read.
const BATCH: usize = 64;
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest UDP payload; RFC 5426 has no way to split a message.
const UDP_MAX: usize = 65_507;

/// Where messages go and how.
pub struct Target {
    host: String,
    port: u16,
    kind: Kind,
}

enum Kind {
    Tls(TlsConnector),
    Udp,
    /// RFC 5425 framing without TLS: the tests' stand-in for an ARR.
    #[cfg(test)]
    Tcp,
}

trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> Io for T {}

impl Target {
    /// From `[atna.audit]`; the client certificate falls back to the
    /// frontend's, the gateway's own identity.
    pub fn from_config(config: &Config, sender: &AuditSenderConfig) -> Result<Self> {
        let kind = match sender.transport {
            AuditTransport::Udp => Kind::Udp,
            AuditTransport::Tls => {
                let (cert, key) = match (&sender.tls_client_cert, &sender.tls_client_key) {
                    (Some(c), Some(k)) => (Some(c.as_path()), Some(k.as_path())),
                    _ => (config.frontend.tls_cert.as_deref(), config.frontend.tls_key.as_deref()),
                };
                let ca: Vec<&std::path::Path> = sender.tls_ca_cert.as_deref().into_iter().collect();
                let tls = build_pinned_rustls_client_config(
                    &ca,
                    cert,
                    key,
                    &[&rustls::version::TLS13, &rustls::version::TLS12],
                )
                .context("[atna.audit] TLS")?;
                Kind::Tls(TlsConnector::from(Arc::new(tls)))
            }
        };
        Ok(Target { host: sender.host.trim().to_string(), port: sender.port(), kind })
    }

    fn describe(&self) -> String {
        let scheme = match self.kind {
            Kind::Tls(_) => "tls",
            Kind::Udp => "udp",
            #[cfg(test)]
            Kind::Tcp => "tcp",
        };
        format!("{scheme}://{}:{}", self.host, self.port)
    }

    async fn connect(&self) -> Result<Connection> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((self.host.as_str(), self.port)).await?.collect();
        let addr = *addrs.first().ok_or_else(|| anyhow!("{} does not resolve", self.host))?;
        // Each address in turn: `localhost` is `::1` first on Windows.
        let tcp = || async {
            let mut last = None;
            for addr in &addrs {
                match TcpStream::connect(addr).await {
                    Ok(tcp) => {
                        tcp.set_nodelay(true)?;
                        return Ok(tcp);
                    }
                    Err(e) => last = Some(e),
                }
            }
            Err(anyhow::Error::from(last.expect("at least one address")))
        };
        Ok(match &self.kind {
            Kind::Tls(connector) => {
                let name = ServerName::try_from(self.host.clone())?;
                let stream: TlsStream<TcpStream> = connector.connect(name, tcp().await?).await?;
                Connection::Stream(Box::new(stream))
            }
            Kind::Udp => {
                let bind: SocketAddr = if addr.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
                let socket = UdpSocket::bind(bind).await?;
                socket.connect(addr).await?;
                Connection::Udp(socket)
            }
            #[cfg(test)]
            Kind::Tcp => Connection::Stream(Box::new(tcp().await?)),
        })
    }
}

enum Connection {
    /// RFC 5425 octet-counted frames.
    Stream(Box<dyn Io>),
    Udp(UdpSocket),
}

impl Connection {
    /// Whether the ARR has closed the connection. A syslog receiver sends
    /// nothing, so anything readable is a close or an error.
    async fn closed(&mut self) -> bool {
        match self {
            Connection::Stream(stream) => {
                let mut buf = [0u8; 64];
                tokio::time::timeout(Duration::ZERO, stream.read(&mut buf)).await.is_ok()
            }
            Connection::Udp(_) => false,
        }
    }

    /// Write `messages`; oversized UDP messages are skipped and counted.
    async fn send(&mut self, messages: &[&[u8]], status: &SenderStatus) -> Result<()> {
        match self {
            Connection::Stream(stream) => {
                for message in messages {
                    stream.write_all(&octet_counted(message)).await?;
                }
                stream.flush().await?;
            }
            Connection::Udp(socket) => {
                for message in messages {
                    if message.len() > UDP_MAX {
                        warn!(bytes = message.len(), "Audit message too large for UDP; not sent");
                        status.oversized.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    socket.send(message).await?;
                }
            }
        }
        Ok(())
    }
}

/// What the Audit page shows about forwarding.
#[derive(Default)]
pub struct SenderStatus {
    connected: AtomicBool,
    sent: AtomicU64,
    oversized: AtomicU64,
    last_error: Mutex<Option<String>>,
}

#[derive(Debug, Serialize)]
pub struct SenderReport {
    pub target: String,
    pub connected: bool,
    pub sent: u64,
    pub backlog_bytes: u64,
    pub oversized: u64,
    pub last_error: Option<String>,
}

impl SenderStatus {
    fn failed(&self, error: String) {
        self.connected.store(false, Ordering::Relaxed);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
    }
}

/// A running sender and what it reports.
pub struct Forwarder {
    pub spool: Arc<Spool>,
    pub wake: Arc<Notify>,
    pub status: Arc<SenderStatus>,
    target: String,
}

impl Forwarder {
    pub fn new(spool: Arc<Spool>, target: &Target) -> Self {
        Forwarder {
            spool,
            wake: Arc::new(Notify::new()),
            status: Arc::new(SenderStatus::default()),
            target: target.describe(),
        }
    }

    pub fn report(&self) -> SenderReport {
        let s = &self.status;
        SenderReport {
            target: self.target.clone(),
            connected: s.connected.load(Ordering::Relaxed),
            sent: s.sent.load(Ordering::Relaxed),
            backlog_bytes: self.spool.pending(),
            oversized: s.oversized.load(Ordering::Relaxed),
            last_error: s.last_error.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        }
    }
}

/// Send until `drain` turns true and the spool is empty, or `drain` turns
/// true while the ARR cannot be reached; what is left stays spooled.
pub async fn run(target: Target, spool: Arc<Spool>, wake: Arc<Notify>, status: Arc<SenderStatus>, mut drain: watch::Receiver<bool>) {
    let mut conn: Option<Connection> = None;
    let mut backoff = BACKOFF_MIN;
    let describe = target.describe();
    loop {
        let reading = Arc::clone(&spool);
        let batch = match tokio::task::spawn_blocking(move || reading.read(BATCH)).await {
            Ok(Ok(batch)) => batch,
            Ok(Err(e)) => {
                warn!(error = %format!("{e:#}"), "Audit spool cannot be read");
                Vec::new()
            }
            Err(e) => {
                warn!(error = %e, "Audit spool reader failed");
                Vec::new()
            }
        };
        if batch.is_empty() {
            if *drain.borrow() {
                break;
            }
            tokio::select! {
                _ = wake.notified() => {}
                _ = drain.changed() => {}
            }
            continue;
        }

        if let Some(c) = conn.as_mut()
            && c.closed().await
        {
            debug!(arr = %describe, "Audit Record Repository closed the connection");
            conn = None;
        }
        let c = match conn.as_mut() {
            Some(c) => c,
            None => match tokio::time::timeout(CONNECT_TIMEOUT, target.connect()).await {
                Ok(Ok(c)) => {
                    info!(arr = %describe, "Connected to the Audit Record Repository");
                    status.connected.store(true, Ordering::Relaxed);
                    backoff = BACKOFF_MIN;
                    conn.insert(c)
                }
                failure => {
                    let error = match failure {
                        Ok(Err(e)) => format!("{e:#}"),
                        _ => "connection timed out".to_string(),
                    };
                    warn!(arr = %describe, error = %error, backlog = spool.pending(), "Audit Record Repository unreachable");
                    status.failed(error);
                    if !wait(&mut backoff, &mut drain).await {
                        break;
                    }
                    continue;
                }
            },
        };

        let messages: Vec<&[u8]> = batch.iter().map(|s| s.message.as_slice()).collect();
        match c.send(&messages, &status).await {
            Ok(()) => {
                let to = batch.last().expect("not empty").next;
                if let Err(e) = spool.commit(to) {
                    warn!(error = %format!("{e:#}"), "Audit spool position not saved; messages may be sent again");
                }
                status.sent.fetch_add(batch.len() as u64, Ordering::Relaxed);
                debug!(count = batch.len(), "Audit messages sent");
            }
            Err(e) => {
                let error = format!("{e:#}");
                warn!(arr = %describe, error = %error, "Sending audit messages failed; they stay spooled");
                status.failed(error);
                conn = None;
                if !wait(&mut backoff, &mut drain).await {
                    break;
                }
            }
        }
    }
    if let Some(Connection::Stream(mut stream)) = conn {
        let _ = stream.shutdown().await;
    }
}

/// Sleep for the backoff, doubling it; `false` when shutdown asked to stop
/// meanwhile, or had already.
async fn wait(backoff: &mut Duration, drain: &mut watch::Receiver<bool>) -> bool {
    if *drain.borrow() {
        return false;
    }
    let delay = *backoff;
    *backoff = (*backoff * 2).min(BACKOFF_MAX);
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = drain.changed() => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::TcpListener;

    /// A syslog receiver over plain TCP is enough to test framing and
    /// recovery; TLS is the connector's business.
    fn tcp(port: u16) -> Target {
        Target { host: "127.0.0.1".into(), port, kind: Kind::Tcp }
    }

    struct Running {
        drain: watch::Sender<bool>,
        wake: Arc<Notify>,
        status: Arc<SenderStatus>,
        task: tokio::task::JoinHandle<()>,
    }

    fn start(target: Target, spool: &Arc<Spool>) -> Running {
        let (drain, rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let status = Arc::new(SenderStatus::default());
        let task = tokio::spawn(run(target, Arc::clone(spool), Arc::clone(&wake), Arc::clone(&status), rx));
        Running { drain, wake, status, task }
    }

    impl Running {
        async fn stop(self) {
            self.drain.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(5), self.task).await.unwrap().unwrap();
        }
    }

    fn spool(dir: &std::path::Path, messages: &[&str]) -> Arc<Spool> {
        let spool = Arc::new(Spool::open(dir, 1 << 20).unwrap());
        spool.append(&messages.iter().map(|m| m.as_bytes().to_vec()).collect::<Vec<_>>()).unwrap();
        spool
    }

    /// Read RFC 5425 frames from `stream` until `n` have arrived.
    async fn frames(stream: TcpStream, n: usize) -> Vec<String> {
        let mut reader = tokio::io::BufReader::new(stream);
        let mut out = Vec::new();
        while out.len() < n {
            let mut len = Vec::new();
            if reader.read_until(b' ', &mut len).await.unwrap() == 0 {
                break;
            }
            let len: usize = std::str::from_utf8(&len[..len.len() - 1]).unwrap().parse().unwrap();
            let mut msg = vec![0; len];
            reader.read_exact(&mut msg).await.unwrap();
            out.push(String::from_utf8(msg).unwrap());
        }
        out
    }

    #[tokio::test]
    async fn udp_sends_one_datagram_per_message() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = Target { host: "127.0.0.1".into(), port: receiver.local_addr().unwrap().port(), kind: Kind::Udp };
        let mut conn = target.connect().await.unwrap();
        let status = SenderStatus::default();
        conn.send(&[b"<85>1 one", b"<85>1 two", &vec![b'x'; UDP_MAX + 1]], &status).await.unwrap();
        let mut buf = [0u8; 128];
        let n = receiver.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"<85>1 one");
        let n = receiver.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"<85>1 two");
        assert_eq!(status.oversized.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn spooled_messages_arrive_framed_and_in_order_then_are_committed() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path(), &["<85>1 one", "<85>1 zwei ü", "<85>1 three"]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sender = start(tcp(listener.local_addr().unwrap().port()), &spool);
        let (stream, _) = listener.accept().await.unwrap();
        assert_eq!(frames(stream, 3).await, ["<85>1 one", "<85>1 zwei ü", "<85>1 three"]);
        sender.stop().await;
        assert_eq!(spool.pending(), 0);
    }

    #[tokio::test]
    async fn an_unreachable_arr_leaves_everything_spooled_for_the_next_run() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path(), &["<85>1 kept"]);
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
        let sender = start(tcp(closed), &spool);
        while sender.status.last_error.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        sender.stop().await;
        assert!(spool.pending() > 0);

        // The next start, with the ARR back.
        let spool = Arc::new(Spool::open(dir.path(), 1 << 20).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sender = start(tcp(listener.local_addr().unwrap().port()), &spool);
        let (stream, _) = listener.accept().await.unwrap();
        assert_eq!(frames(stream, 1).await, ["<85>1 kept"]);
        sender.stop().await;
        assert_eq!(spool.pending(), 0);
    }

    /// RFC 5425 for real: an ARR that requires a client certificate, built
    /// like the gateway's own frontend listener, receives the frames.
    #[tokio::test]
    async fn tls_with_a_client_certificate_reaches_an_arr_that_requires_one() {
        use crate::config::FrontendClientAuthMode;
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair};
        static TLS13_ONLY: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];

        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, contents).unwrap();
            p
        };
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(vec![]).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.distinguished_name.push(DnType::CommonName, "site ca");
        let ca = CertifiedIssuer::self_signed(ca, ca_key).unwrap();
        let client_key = KeyPair::generate().unwrap();
        let mut client = CertificateParams::new(vec![]).unwrap();
        client.distinguished_name.push(DnType::CommonName, "gateway");
        client.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client = client.signed_by(&client_key, &ca).unwrap();
        let server_key = KeyPair::generate().unwrap();
        let server = CertificateParams::new(vec!["localhost".to_string()]).unwrap().self_signed(&server_key).unwrap();

        let server_cert = write("arr.pem", &server.pem());
        let arr_tls = crate::frontend_tls::build_server_tls(
            &server_cert,
            &write("arr-key.pem", &server_key.serialize_pem()),
            &TLS13_ONLY,
            FrontendClientAuthMode::Required,
            Some(&write("ca.pem", &ca.pem())),
            None,
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(arr_tls));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let cfg: Config = toml::from_str(&format!(
            "[atna.audit]\nhost = \"localhost\"\nport = {}\ntls_ca_cert = '{}'\ntls_client_cert = '{}'\ntls_client_key = '{}'\n",
            listener.local_addr().unwrap().port(),
            server_cert.display(),
            write("gw.pem", &client.pem()).display(),
            write("gw-key.pem", &client_key.serialize_pem()).display(),
        ))
        .unwrap();
        let target = Target::from_config(&cfg, cfg.audit_sender().unwrap()).unwrap();
        assert_eq!(target.describe(), format!("tls://localhost:{}", listener.local_addr().unwrap().port()));

        let spool = spool(dir.path(), &["<85>1 over tls"]);
        let sender = start(target, &spool);
        let step = Duration::from_secs(10);
        let (tcp, _) = tokio::time::timeout(step, listener.accept()).await.expect("connected").unwrap();
        let mut tls = tokio::time::timeout(step, acceptor.accept(tcp)).await.expect("handshake done").expect("mutual TLS handshake");
        assert!(tls.get_ref().1.peer_certificates().is_some_and(|c| !c.is_empty()), "the gateway presented its certificate");
        let mut got = vec![0u8; "14 <85>1 over tls".len()];
        tokio::time::timeout(step, tls.read_exact(&mut got)).await.expect("frame read").unwrap();
        assert_eq!(got, b"14 <85>1 over tls");
        sender.stop().await;
    }

    #[tokio::test]
    async fn a_connection_the_arr_closed_is_replaced_before_the_next_batch() {
        let dir = tempfile::tempdir().unwrap();
        let spool = spool(dir.path(), &["<85>1 first"]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sender = start(tcp(listener.local_addr().unwrap().port()), &spool);
        let (stream, _) = listener.accept().await.unwrap();
        assert_eq!(frames(stream, 1).await, ["<85>1 first"]); // and closed
        tokio::time::sleep(Duration::from_millis(100)).await;

        spool.append(&[b"<85>1 second".to_vec()]).unwrap();
        sender.wake.notify_one();
        let (stream, _) = listener.accept().await.unwrap();
        assert_eq!(frames(stream, 1).await, ["<85>1 second"]);
        sender.stop().await;
    }
}
