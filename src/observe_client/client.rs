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

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    time::Duration,
};

use super::protocol::{Request, Response, SubscriptionDto};
use crate::snapshot::{Hello, Snapshot, PROTOCOL_VERSION};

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

pub struct Client {
    reader: BufReader<ReadHalf>,
    writer: WriteHalf,
}

impl Client {
    pub fn connect(endpoint: &Path) -> Result<Self, ClientError> {
        let (read, write) = connect_streams(endpoint)?;
        Ok(Self {
            reader: BufReader::new(read),
            writer: write,
        })
    }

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

    /// Identity and static config.  Must be the first call on a connection.
    pub fn hello(&mut self) -> Result<Hello, ClientError> {
        match self.exchange(&Request::Hello { proto: PROTOCOL_VERSION })? {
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
        match self.exchange(&Request::Poll { since_log_seq, since_xfer_seq })? {
            Response::Snapshot(s) => Ok(*s),
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }

    pub fn list_subscriptions(&mut self) -> Result<Vec<SubscriptionDto>, ClientError> {
        match self.exchange(&Request::ListSubscriptions)? {
            Response::Subscriptions { items } => Ok(items),
            Response::Error { message } => Err(ClientError::Protocol(message)),
            other => Err(ClientError::Protocol(format!("unexpected reply: {other:?}"))),
        }
    }

    pub fn delete_subscription(&mut self, id: &str) -> Result<(), ClientError> {
        match self.exchange(&Request::DeleteSubscription { id: id.to_string() })? {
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

    // A wedged service must not freeze the TUI or the tray poll thread.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let write = stream.try_clone()?;
    Ok((Box::new(stream), Box::new(write)))
}

#[cfg(windows)]
fn connect_streams(endpoint: &Path) -> Result<(ReadHalf, WriteHalf), ClientError> {
    use std::fs::OpenOptions;

    // A named pipe client is an ordinary file handle opened for read+write.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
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
