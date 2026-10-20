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
//! DIMSE association lifecycle (SCU — outbound connections to a PACS).
//!
//! Each call to `establish_association` opens a new TCP connection and
//! negotiates a DICOM association.  Call sites run inside
//! `tokio::task::spawn_blocking`; tokio's blocking thread pool provides the
//! parallelism — one blocking thread per concurrent QIDO request.

use std::cell::Cell;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dicom_ul::{
    association::client::TlsStream, pdu::AssociationRJResult, ClientAssociation,
    ClientAssociationOptions,
};
use tracing::{debug, info, warn};

use crate::backend::tls::{self, OutboundTlsPaths};
use crate::config::DimseClientConfig;
use crate::error::{GatewayError, Result};
use crate::dimse::VERIFICATION_SOP_CLASS;

use super::contexts::StorageContexts;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// A PACS that stops reading would otherwise block a send, and the worker and
/// pool slot with it, for good.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);


// ─── Transfer syntax UIDs ─────────────────────────────────────────────────────

/// Implicit VR Little Endian — the universal baseline for DIMSE commands.
pub const IMPLICIT_VR_LE: &str = "1.2.840.10008.1.2";
/// Explicit VR Little Endian — preferred for data.
pub const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

// ─── Abstract syntax UIDs ─────────────────────────────────────────────────────

/// Study Root Query/Retrieve — FIND (used by QIDO-RS)
pub const STUDY_ROOT_FIND: &str = "1.2.840.10008.5.1.4.1.2.2.1";
/// Study Root Query/Retrieve — GET (used by WADO-RS)
pub const STUDY_ROOT_GET: &str = "1.2.840.10008.5.1.4.1.2.2.3";
/// Study Root Query/Retrieve — MOVE (used by C-MOVE SCU)
pub const STUDY_ROOT_MOVE: &str = "1.2.840.10008.5.1.4.1.2.2.2";

// ─── Storage contexts ─────────────────────────────────────────────────────────

/// The contexts of an outbound C-STORE association: one per distinct
/// `(SOP class, transfer syntax)` pair, each also offering Explicit VR LE and
/// Implicit VR LE — the one syntax every storage SCP must accept — capped at
/// the association's limit. Every sender transcodes an instance to the
/// syntax its context was accepted with (`transcode_dataset`), so the
/// destination is free to pick any of them.
pub fn cstore_contexts(sop_classes: &[(String, String)]) -> StorageContexts {
    let mut contexts = StorageContexts::new(0);
    for (abs_syn, ts) in sop_classes {
        contexts.add_distinct(abs_syn, &[ts.as_str(), EXPLICIT_VR_LE, IMPLICIT_VR_LE]);
    }
    contexts
}

// ─── Association establishment ────────────────────────────────────────────────

// dicom-ul opens the socket itself, so Nagle is switched off once the
// association is up; negotiation is a single PDU each way and cannot stall.
// See `crate::dimse::disable_nagle`.

fn without_nagle(
    mut assoc: dicom_ul::ClientAssociation<TcpStream>,
) -> dicom_ul::ClientAssociation<TcpStream> {
    crate::dimse::disable_nagle(assoc.inner_stream());
    assoc
}

fn without_nagle_tls(
    mut assoc: dicom_ul::ClientAssociation<TlsStream>,
) -> dicom_ul::ClientAssociation<TlsStream> {
    crate::dimse::disable_nagle(&assoc.inner_stream().sock);
    assoc
}

/// Pauses before each retry of an association the peer turned away with a
/// *transient* A-ASSOCIATE-RJ — typically its association limit, when other
/// callers hold the slots for a moment. About 1.8 s in all: long enough to
/// outlast a large transfer on a neighbouring association, short enough that
/// a PACS that stays full still gets its failure reported promptly.
const REJECTED_RETRY_PAUSES_MS: &[u64] = &[10, 50, 200, 500, 1000];

/// Run `attempt` until it succeeds, fails for a reason `retryable` rejects, or
/// the pauses run out.
///
/// Nothing above this layer reschedules a failed operation: a C-GET refused
/// once is an image the requester never receives. The caller keeps its
/// outbound-association permit across the pauses, so the slot does not go to
/// another operation that would be turned away the same way.
fn retry_rejected<T, E: std::fmt::Display>(
    pauses_ms: &[u64],
    mut attempt: impl FnMut() -> std::result::Result<T, E>,
    retryable: impl Fn(&E) -> bool,
    fail: impl Fn(E) -> GatewayError,
    mut pause: impl FnMut(Duration),
) -> Result<T> {
    let mut pauses = pauses_ms.iter();
    let mut retries = 0usize;
    loop {
        match attempt() {
            Ok(value) => {
                if retries > 0 {
                    info!(retries, "DIMSE association accepted after retrying");
                }
                return Ok(value);
            }
            Err(e) if retryable(&e) => {
                let Some(&ms) = pauses.next() else {
                    warn!(retries, error = %e, "DIMSE association still rejected, giving up");
                    return Err(GatewayError::BackendBusy(format!(
                        "association still rejected after {retries} retries: {e}"
                    )));
                };
                retries += 1;
                debug!(retry = retries, pause_ms = ms, error = %e, "DIMSE association rejected, retrying");
                pause(Duration::from_millis(ms));
            }
            Err(e) => return Err(fail(e)),
        }
    }
}

/// Only a rejection the peer actually sent and marked transient is worth
/// another attempt. A connect failure is not: when the PACS is down, retrying
/// would multiply the connect timeout for every operation.
fn is_transient_rejection(e: &dicom_ul::association::Error) -> bool {
    matches!(
        e,
        dicom_ul::association::Error::Rejected { association_rj, .. }
            if association_rj.result == AssociationRJResult::Transient
    )
}

/// Turn a failed association establishment into the gateway's error.
///
/// dicom-ul 0.10 misreports a peer that sent no A-ASSOCIATE response at all —
/// silent until the read timeout, or hanging up — as "TLS not enabled, but
/// peer seems to be sending TLS data": the TLS sniffing it runs after a failed
/// read accepts an empty buffer. How long the attempt took tells the cases apart.
fn establish_failure(e: dicom_ul::association::Error, elapsed: Duration) -> GatewayError {
    use dicom_ul::association::Error as UlError;
    match e {
        UlError::TlsNotSupported if elapsed + Duration::from_secs(1) >= READ_TIMEOUT => {
            GatewayError::BackendTimeout(format!(
                "no A-ASSOCIATE response within {} s",
                READ_TIMEOUT.as_secs()
            ))
        }
        UlError::TlsNotSupported => GatewayError::Dimse(format!(
            "no A-ASSOCIATE response after {} ms: the peer closed the connection, or expects DICOM-TLS",
            elapsed.as_millis()
        )),
        UlError::Timeout { .. } => GatewayError::BackendTimeout(e.to_string()),
        other => GatewayError::Dimse(other.to_string()),
    }
}

fn establish_retrying(
    opts: ClientAssociationOptions<'_>,
    addr: String,
) -> Result<ClientAssociation<TcpStream>> {
    // Start of the latest attempt, for `establish_failure`.
    let started = Cell::new(Instant::now());
    crate::perf::dimse::associating(|| retry_rejected(
        REJECTED_RETRY_PAUSES_MS,
        || {
            started.set(Instant::now());
            opts.clone().establish(addr.as_str())
        },
        is_transient_rejection,
        |e| establish_failure(e, started.get().elapsed()),
        std::thread::sleep,
    ))
    .map(without_nagle)
}

fn establish_tls_retrying(
    opts: ClientAssociationOptions<'_>,
    addr: String,
) -> Result<ClientAssociation<TlsStream>> {
    let started = Cell::new(Instant::now());
    crate::perf::dimse::associating(|| retry_rejected(
        REJECTED_RETRY_PAUSES_MS,
        || {
            started.set(Instant::now());
            opts.clone().establish_tls(addr.as_str())
        },
        is_transient_rejection,
        |e| establish_failure(e, started.get().elapsed()),
        std::thread::sleep,
    ))
    .map(without_nagle_tls)
}

// C-ECHO is deliberately not retried: it is a health probe, and a peer at its
// limit should show up as such rather than as a slow success.

/// Open a new DIMSE association to the configured PACS and negotiate the
/// presentation contexts needed for C-FIND operations.
///
/// **This function blocks** — it must be called from inside
/// `tokio::task::spawn_blocking`.
pub fn establish_association(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    establish_retrying(opts, addr)
}

/// The service contexts of a C-GET association: Study Root GET, and Study
/// Root FIND when `storage` makes room for it (see
/// [`StorageContexts::with_find`]).
fn cget_service_contexts<'a>(
    mut options: ClientAssociationOptions<'a>,
    storage: &StorageContexts,
) -> ClientAssociationOptions<'a> {
    options = options.with_presentation_context(STUDY_ROOT_GET, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    if storage.proposes_find() {
        options = options.with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    }
    options
}

/// Open a DIMSE association negotiating Study Root C-GET plus `storage`, the
/// classes the PACS may send C-STORE sub-operations back for on the same
/// association (PS3.4 §C.4.3). `storage` must have been built with room for
/// the one Study Root GET context, and proposes Study Root FIND as well when
/// it was built [with room for it](StorageContexts::with_find).
///
/// **This function blocks.**
pub fn establish_association_cget(
    cfg: &DimseClientConfig,
    storage: &StorageContexts,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        contexts = storage.total(),
        "Opening DIMSE association (C-GET)"
    );

    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length);
    options = cget_service_contexts(options, storage);
    options = storage.apply_scp_roles(storage.apply(options));

    if let Some(tok) = token { options = options.jwt(tok); }
    establish_retrying(options, addr)
}

/// Open a DIMSE-TLS association negotiating Study Root C-FIND.
/// Requires `cfg.tls_server_name` to be set.
///
/// **This function blocks.**
pub fn establish_association_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(STUDY_ROOT_FIND, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    establish_tls_retrying(opts, addr)
}

/// Open a DIMSE association negotiating Study Root C-MOVE.
///
/// **This function blocks.**
pub fn establish_association_cmove(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association (C-MOVE)"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(
            STUDY_ROOT_MOVE,
            vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE],
        );
    if let Some(tok) = token { opts = opts.jwt(tok); }
    establish_retrying(opts, addr)
}

/// Open a DIMSE-TLS association negotiating Study Root C-MOVE.
///
/// **This function blocks.**
pub fn establish_association_cmove_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association (C-MOVE)"
    );
    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(
            STUDY_ROOT_MOVE,
            vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE],
        )
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    establish_tls_retrying(opts, addr)
}

/// Open a DIMSE-TLS association negotiating Study Root C-GET plus `storage`.
///
/// **This function blocks.**
pub fn establish_association_cget_tls(
    cfg: &DimseClientConfig,
    storage: &StorageContexts,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        contexts = storage.total(),
        "Opening DIMSE-TLS association (C-GET)"
    );
    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .tls_config(tls)
        .server_name(server_name);
    options = cget_service_contexts(options, storage);
    options = storage.apply_scp_roles(storage.apply(options));
    if let Some(tok) = token { options = options.jwt(tok); }
    establish_tls_retrying(options, addr)
}

/// Open a DIMSE-TLS association for outbound C-STORE operations.
///
/// **This function blocks.**
pub fn establish_association_cstore_tls(
    cfg: &DimseClientConfig,
    sop_classes: &[(String, String)],
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        n_sop_classes = sop_classes.len(),
        "Opening DIMSE-TLS association (C-STORE)"
    );
    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .tls_config(tls)
        .server_name(server_name);
    options = cstore_contexts(sop_classes).apply(options);
    if let Some(tok) = token { options = options.jwt(tok); }
    establish_tls_retrying(options, addr)
}

// ─── TLS config builder ───────────────────────────────────────────────────────

fn build_client_tls(cfg: &DimseClientConfig) -> anyhow::Result<Arc<rustls::ClientConfig>> {
    tls::build_rustls_client_config(OutboundTlsPaths {
        ca_cert: cfg.tls_ca_cert.as_deref(),
        client_cert: cfg.tls_client_cert.as_deref(),
        client_key: cfg.tls_client_key.as_deref(),
    })
}

/// Open a DIMSE association negotiating Verification SOP Class for C-ECHO.
pub fn establish_association_echo(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        "Opening DIMSE association (C-ECHO)"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE]);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    let started = Instant::now();
    crate::perf::dimse::associating(|| opts.establish(addr))
        .map(without_nagle)
        .map_err(|e| establish_failure(e, started.elapsed()))
}

/// Open a DIMSE-TLS association negotiating Verification SOP Class for C-ECHO.
pub fn establish_association_echo_tls(
    cfg: &DimseClientConfig,
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TlsStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tls = build_client_tls(cfg).map_err(|e| GatewayError::Dimse(e.to_string()))?;
    let server_name = cfg.tls_server_name.as_deref().unwrap_or(cfg.host.as_str());
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        sni     = %server_name,
        "Opening DIMSE-TLS association (C-ECHO)"
    );

    let mut opts = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length)
        .with_presentation_context(VERIFICATION_SOP_CLASS, vec![IMPLICIT_VR_LE, EXPLICIT_VR_LE])
        .tls_config(tls)
        .server_name(server_name);
    if let Some(tok) = token { opts = opts.jwt(tok); }
    let started = Instant::now();
    crate::perf::dimse::associating(|| opts.establish_tls(addr))
        .map(without_nagle_tls)
        .map_err(|e| establish_failure(e, started.elapsed()))
}

/// Open a DIMSE association negotiating the given `(abstract_syntax, transfer_syntax)`
/// pairs for outbound C-STORE operations (see [`cstore_contexts`]).
///
/// **This function blocks.**
pub fn establish_association_cstore(
    cfg: &DimseClientConfig,
    sop_classes: &[(String, String)],
    token: Option<&str>,
) -> Result<dicom_ul::ClientAssociation<TcpStream>> {
    let addr = format!("{}:{}", cfg.host, cfg.port);
    debug!(
        calling = %cfg.calling_ae_title,
        called  = %cfg.called_ae_title,
        addr    = %addr,
        n_sop_classes = sop_classes.len(),
        "Opening DIMSE association (C-STORE)"
    );

    let mut options = ClientAssociationOptions::new()
        .calling_ae_title(&cfg.calling_ae_title)
        .called_ae_title(&cfg.called_ae_title)
        .connection_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .write_timeout(WRITE_TIMEOUT)
        .max_pdu_length(cfg.max_pdu_length);
    options = cstore_contexts(sop_classes).apply(options);

    if let Some(tok) = token { options = options.jwt(tok); }
    establish_retrying(options, addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `retry_rejected` over scripted attempt outcomes, recording pauses.
    fn run(outcomes: Vec<std::result::Result<u8, &'static str>>) -> (Result<u8>, usize, Vec<u64>) {
        let mut outcomes = outcomes.into_iter();
        let mut attempts = 0;
        let mut paused = Vec::new();
        let result = retry_rejected(
            &[10, 50],
            || { attempts += 1; outcomes.next().expect("no attempt beyond the script") },
            |e| *e == "busy",
            |e| GatewayError::Dimse(e.to_string()),
            |d| paused.push(d.as_millis() as u64),
        );
        (result, attempts, paused)
    }

    #[test]
    fn retries_a_transient_rejection_until_accepted() {
        let (result, attempts, paused) = run(vec![Err("busy"), Err("busy"), Ok(7)]);
        assert_eq!(result.unwrap(), 7);
        assert_eq!((attempts, paused), (3, vec![10, 50]));
    }

    #[test]
    fn gives_up_once_the_pauses_run_out() {
        let (result, attempts, paused) = run(vec![Err("busy"), Err("busy"), Err("busy")]);
        assert!(matches!(result, Err(GatewayError::BackendBusy(_))), "still refused means busy");
        assert_eq!((attempts, paused), (3, vec![10, 50]));
    }

    #[test]
    fn a_silent_peer_is_a_timeout_not_a_tls_mismatch() {
        let e = establish_failure(dicom_ul::association::Error::TlsNotSupported, READ_TIMEOUT);
        assert!(matches!(e, GatewayError::BackendTimeout(_)), "{e}");
    }

    #[test]
    fn a_peer_hanging_up_at_once_is_not_called_a_tls_mismatch() {
        let e = establish_failure(dicom_ul::association::Error::TlsNotSupported, Duration::from_millis(3));
        assert!(matches!(&e, GatewayError::Dimse(m) if m.contains("closed the connection")), "{e}");
    }

    #[test]
    fn does_not_retry_other_failures() {
        let (result, attempts, paused) = run(vec![Err("connection refused")]);
        assert!(result.is_err());
        assert_eq!((attempts, paused), (1, vec![]));
    }
}
