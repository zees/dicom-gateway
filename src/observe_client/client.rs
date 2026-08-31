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
//! Blocking client for the observe endpoint.
//!
//! Synchronous on purpose: both consumers (the `attach` TUI render loop and the
//! tray application's poll thread) are plain threads with no runtime of their
//! own, and a request/response exchange every few hundred milliseconds needs
//! nothing more.
//!
//! The exchange runs on a worker thread the [`Client`] owns, because a blocking
//! read has no portable timeout: a Unix socket takes `SO_RCVTIMEO`, but the
//! Windows transport is a named pipe opened as an ordinary file handle, which
//! has no equivalent.  Waiting on a channel instead gives both platforms the
//! same budget, at the price of abandoning the connection when it expires.

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender},
    time::Duration,
};

use super::protocol::{Request, Response, SubscriptionDto};
use crate::snapshot::{Hello, Snapshot, PROTOCOL_VERSION};

/// How long one request/response exchange may take before the caller gives up.
///
/// Both consumers poll on a timer and treat any failure as "not reachable this
/// round", so a slow answer is worth no more than a missed round.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(5);

/// Windows only: the access a client of the observe pipe asks for.
///
/// `FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | SYNCHRONIZE` —
/// enough to carry the request/response exchange and nothing else.  Opening
/// with plain `read(true).write(true)` would ask for `GENERIC_WRITE`, which
/// expands to `FILE_GENERIC_WRITE` and so carries `FILE_CREATE_PIPE_INSTANCE`
/// (0x0004): the right to stand up another instance of this pipe name and
/// answer clients in the service's place.  The server grants an operator
/// exactly this mask, so asking for more would simply be denied.
#[cfg(windows)]
pub const PIPE_CLIENT_ACCESS: u32 = 0x0010_0083;

#[derive(Debug)]
pub enum ClientError {
    /// Nothing is listening — the instance is not running.
    NotRunning(String),
    /// Connected, but the exchange failed.
    Io(std::io::Error),
    /// The service reported an error, or spoke a protocol we do not understand.
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(p) => {
                write!(f, "no instance is listening on {p}")
            }
            ClientError::Io(e) => write!(f, "{e}"),
            ClientError::Protocol(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        ClientError::Io(e)
    }
}

/// The transport is a Unix socket on unix and a named pipe on Windows, so both
/// halves of the connection are erased behind trait objects.
type ReadHalf = Box<dyn Read + Send>;
type WriteHalf = Box<dyn Write + Send>;

/// The blocking side of the connection.  Lives on the worker thread, which is
/// the one place a read is allowed to park for as long as it likes.
struct Conn {
    reader: BufReader<ReadHalf>,
    writer: WriteHalf,
}

impl Conn {
    fn exchange(&mut self, request: &Request) -> Result<Response, ClientError> {
        let mut payload = serde_json::to_vec(request)
            .map_err(|e| ClientError::Protocol(format!("cannot encode request: {e}")))?;
        payload.push(b'\n');
        self.writer.write_all(&payload)?;
        self.writer.flush()?;

        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Err(ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the instance closed the connection",
            )));
        }

        serde_json::from_str::<Response>(&line)
            .map_err(|e| ClientError::Protocol(format!("cannot decode response: {e}")))
    }
}

/// Channels to the worker.  Dropping this closes the request channel, which
/// ends the worker and with it the connection.
struct Worker {
    requests: Sender<Request>,
    responses: Receiver<Result<Response, ClientError>>,
}

pub struct Client {
    /// `None` once an exchange has timed out: the worker still owns the
    /// connection at that point, so this client can never speak again.
    worker: Option<Worker>,
    timeout: Duration,
}

/// The worker is no longer reachable, so neither is the instance.
fn worker_gone(what: &str) -> ClientError {
    ClientError::Io(std::io::Error::new(std::io::ErrorKind::BrokenPipe, what))
}

impl Client {
    pub fn connect(endpoint: &Path) -> Result<Self, ClientError> {
        let (read, write) = connect_streams(endpoint)?;
        Self::over(
            Conn {
                reader: BufReader::new(read),
                writer: write,
            },
            EXCHANGE_TIMEOUT,
        )
    }

    /// Hand `conn` to a worker thread and keep only the channels.
    fn over(mut conn: Conn, timeout: Duration) -> Result<Self, ClientError> {
        let (req_tx, req_rx) = channel::<Request>();
        let (res_tx, res_rx) = channel::<Result<Response, ClientError>>();

        // Detached deliberately: nothing ever joins this thread.  It ends when
        // the client drops the request channel, or — once abandoned by a
        // timeout — when the wedged read finally returns and the send fails.
        std::thread::Builder::new()
            .name("observe-client".into())
            .spawn(move || {
                while let Ok(request) = req_rx.recv() {
                    if res_tx.send(conn.exchange(&request)).is_err() {
                        break;
                    }
                }
            })
            .map_err(ClientError::Io)?;

        Ok(Self {
            worker: Some(Worker {
                requests: req_tx,
                responses: res_rx,
            }),
            timeout,
        })
    }

    fn exchange(&mut self, request: Request) -> Result<Response, ClientError> {
        // Taken for the duration of the call, and put back only if the
        // connection survived it.
        let Some(worker) = self.worker.take() else {
            return Err(worker_gone(
                "the connection was abandoned after an earlier timeout",
            ));
        };

        if worker.requests.send(request).is_err() {
            return Err(worker_gone("the observe client worker stopped"));
        }

        match worker.responses.recv_timeout(self.timeout) {
            // An error still leaves the connection usable — whether a protocol
            // complaint is worth reconnecting over is the caller's decision.
            Ok(result) => {
                self.worker = Some(worker);
                result
            }
            // The worker is still parked in the read and owns the connection,
            // so there is nothing to put back.
            Err(RecvTimeoutError::Timeout) => Err(ClientError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "the instance accepted the connection but did not answer within {}s",
                    self.timeout.as_secs()
                ),
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(worker_gone("the observe client worker stopped"))
            }
        }
    }

    /// Identity and static config.  Must be the first call on a connection.
    pub fn hello(&mut self) -> Result<Hello, ClientError> {
        match self.exchange(Request::Hello { proto: PROTOCOL_VERSION })? {
            Response::Hello(hello) => {
                if hello.proto != PROTOCOL_VERSION {
                    return Err(ClientError::Protocol(format!(
                        "protocol mismatch: service speaks v{}, this build speaks v{PROTOCOL_VERSION}",
                        hello.proto
                    )));
                }
                Ok(*hello)
            }
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }

    pub fn poll(&mut self, since_log_seq: u64, since_xfer_seq: u64) -> Result<Snapshot, ClientError> {
        match self.exchange(Request::Poll { since_log_seq, since_xfer_seq })? {
            Response::Snapshot(s) => Ok(*s),
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }

    pub fn list_subscriptions(&mut self) -> Result<Vec<SubscriptionDto>, ClientError> {
        match self.exchange(Request::ListSubscriptions)? {
            Response::Subscriptions { items } => Ok(items),
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }

    pub fn delete_subscription(&mut self, id: &str) -> Result<(), ClientError> {
        match self.exchange(Request::DeleteSubscription { id: id.to_string() })? {
            Response::Ok => Ok(()),
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }
}

#[cfg(unix)]
fn connect_streams(endpoint: &Path) -> Result<(ReadHalf, WriteHalf), ClientError> {
    use std::os::unix::net::UnixStream;

    let stream = UnixStream::connect(endpoint).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
            ClientError::NotRunning(endpoint.display().to_string())
        }
        _ => ClientError::Io(e),
    })?;

    // What the caller actually waits for is the channel budget in `exchange`.
    // This is only a backstop, so a worker abandoned by a timeout cannot park
    // in `read` for the rest of the process's life; it is deliberately looser
    // than the budget so that the two never race to report the same stall.
    let reap = EXCHANGE_TIMEOUT * 2;
    stream.set_read_timeout(Some(reap))?;
    stream.set_write_timeout(Some(reap))?;

    let write = stream.try_clone()?;
    Ok((Box::new(stream), Box::new(write)))
}

#[cfg(windows)]
fn connect_streams(endpoint: &Path) -> Result<(ReadHalf, WriteHalf), ClientError> {
    use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt};

    // A named pipe client is an ordinary file handle opened for read+write.
    //
    // There is no backstop to set here, unlike the unix path: `File` has no
    // `set_read_timeout`, and a synchronous pipe client only gets one through
    // overlapped I/O.  A wedged service parks this handle until it answers or
    // the pipe breaks, which is precisely why the exchange is worker-owned.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .access_mode(PIPE_CLIENT_ACCESS)
        .open(endpoint)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                ClientError::NotRunning(endpoint.display().to_string())
            }
            _ => ClientError::Io(e),
        })?;

    let write = file.try_clone()?;
    Ok((Box::new(file), Box::new(write)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for a service that accepts the connection and then wedges —
    /// the one failure the transport itself cannot report on either platform.
    struct NeverAnswers;

    impl Read for NeverAnswers {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            // `park` may return spuriously, so the loop is what makes this
            // really mean forever.
            loop {
                std::thread::park();
            }
        }
    }

    /// A client over an arbitrary reader: no socket, no pipe, so the timeout
    /// behaviour is tested identically on every platform.
    fn client_over(read: impl Read + Send + 'static, timeout: Duration) -> Client {
        Client::over(
            Conn {
                reader: BufReader::new(Box::new(read)),
                writer: Box::new(std::io::sink()),
            },
            timeout,
        )
        .expect("cannot spawn the worker")
    }

    #[test]
    fn a_service_that_never_answers_times_out_instead_of_blocking() {
        let budget = Duration::from_millis(200);
        let mut client = client_over(NeverAnswers, budget);

        let started = std::time::Instant::now();
        let err = client
            .hello()
            .expect_err("a wedged service must not produce a reply");

        assert!(
            started.elapsed() >= budget,
            "gave up before spending the budget"
        );
        match err {
            ClientError::Io(e) => assert_eq!(e.kind(), std::io::ErrorKind::TimedOut),
            other => panic!("expected a timeout, got {other:?}"),
        }
    }

    #[test]
    fn a_client_that_timed_out_stays_unusable() {
        let budget = Duration::from_millis(200);
        let mut client = client_over(NeverAnswers, budget);
        let _ = client.hello();

        // The abandoned worker still owns the connection, so a second attempt
        // has to fail at once rather than spend the budget over again.
        let started = std::time::Instant::now();
        assert!(client.poll(0, 0).is_err());
        assert!(
            started.elapsed() < budget,
            "a poisoned client waited instead of failing immediately"
        );
    }

    #[test]
    fn an_answer_within_the_budget_comes_back_normally() {
        let reply = serde_json::to_string(&Response::Ok).expect("cannot encode the reply");
        let mut client = client_over(
            std::io::Cursor::new(format!("{reply}\n").into_bytes()),
            EXCHANGE_TIMEOUT,
        );

        client
            .delete_subscription("sub-1")
            .expect("a prompt reply should arrive intact");
    }
}
