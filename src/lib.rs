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
pub mod auth;
pub mod config;
pub mod config_edit;
/// Paths, identifiers and service state derived from a config file.
/// Shared between the gateway and the tray application.
pub mod instance;
/// Size-rolling log file with age- and count-based retention.
pub mod log_file;
/// Client side of a running instance's observe endpoint.
pub mod observe_client;
pub mod pki;
pub mod probe;
/// Read-only Service Control Manager queries, shared with the tray.
#[cfg(windows)]
pub mod scm;
/// Wire types for the observe endpoint.
pub mod snapshot;
/// Outbound TLS helpers (pinning verifier, reqwest builder).
///
/// Only the `tls` submodule of `backend` is exposed through the library —
/// the rest of `backend` lives in the main binary's module tree.
pub mod backend {
    pub mod tls;
}
