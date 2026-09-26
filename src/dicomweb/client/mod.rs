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

use anyhow::anyhow;
use reqwest::StatusCode;

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DicomWebConfig;
use crate::error::GatewayError;

/// A request that got no response. A timeout is the server being slow (504 at
/// the frontend); anything else is reported as the server failing.
fn request_failed(what: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_timeout() {
        GatewayError::BackendTimeout(format!("{what} request: {e}")).into()
    } else {
        anyhow!("{what} request failed: {e}")
    }
}

/// A failed request in one line for the Performance tab: what kind of failure
/// and its cause, without the URL `reqwest` puts in its own message — a QIDO-RS
/// URL can carry a patient's name.
fn describe(e: &reqwest::Error) -> String {
    let what = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "connection failed"
    } else if e.is_body() || e.is_decode() {
        "response body failed"
    } else {
        "request failed"
    };
    match std::error::Error::source(e) {
        Some(cause) => format!("{what}: {cause}"),
        None => what.to_string(),
    }
}

/// Fail on a non-success response. A server still busy once the retries in
/// [`retry`] ran out is reported as busy, so the frontend can pass the back-off
/// on to its own client.
fn check_status(what: &str, resp: &reqwest::Response) -> anyhow::Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::SERVICE_UNAVAILABLE || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(GatewayError::BackendBusy(format!("{what} {} returned status {status}", resp.url())).into());
    }
    Err(anyhow!("{what} returned status {status}"))
}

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
