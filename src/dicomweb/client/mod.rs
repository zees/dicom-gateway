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
pub mod echo;
pub mod qido;
mod retry;
pub mod stow;
pub mod wado;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;

/// Build the HTTP client for a DICOMweb backend.
///
/// Construct this **once** per backend and share it (via `Client::clone`,
/// which shares the inner connection pool) between the QIDO / WADO / STOW
/// clients and the echo check: TCP+TLS connections are then reused across
/// e.g. a QIDO pre-fetch and the WADO GETs that follow it, and HTTP/2 can
/// multiplex parallel instance GETs over one connection.
pub fn build_http_client(cfg: &DicomWebConfig) -> anyhow::Result<reqwest::Client> {
    tls::build_reqwest_client(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })
}
