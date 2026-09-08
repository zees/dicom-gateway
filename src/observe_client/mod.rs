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
//! Client side of the observe endpoint.
//!
//! Lives in the library because two separate binaries speak it: the gateway's
//! own `attach` subcommand, and the tray application's live-counter poll.  One
//! definition of the wire format means the two cannot drift.
//!
//! The server side stays in the gateway binary, next to the state it exposes.

mod client;
mod protocol;

pub use client::{Client, ClientError};
pub use protocol::{Request, Response, SubscriptionDto};

/// Windows only: the access mask a client opens the pipe with, and therefore
/// the one the server has to grant.  Public so that the server side, which
/// builds the pipe's DACL, cannot drift from the client that has to get in.
#[cfg(windows)]
pub use client::PIPE_CLIENT_ACCESS;
