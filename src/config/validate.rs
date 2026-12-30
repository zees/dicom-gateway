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
//! Whether a configuration can start: every check that would otherwise stop the gateway
//! while it comes up.

use super::audit::validate_audit_receiver;
use super::{
    atna_refusals, claimed_listeners, BackendMode, Config, DicomWebFrontendConfig, DicomWebService,
    DimseService, FhirMode, FrontendMode, RetrieveMethod, AUDIT_MIN_MESSAGE, MAX_SHUTDOWN_WAIT_LIMIT_SECS,
};
use anyhow::{anyhow, Result};
use std::path::Path;

/// Whether `uid` is syntactically a DICOM UID: at most 64 characters of
/// dot-separated numeric components, none empty.
pub(super) fn is_valid_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 64
        && uid.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// What a PEM file has to hold for the loader that will read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pem {
    Certificates,
    PrivateKey,
    Crls,
}

/// Read a certificate or key the way the startup loader will.
///
/// The listeners read this material while coming up and refuse to start
/// without it, so the same reading done here turns "the service did not come
/// back" into a message naming the file, at the moment the path is typed.
pub(crate) fn check_pem(path: &Path, kind: Pem, key: &str) -> Result<()> {
    let pem = std::fs::read(path)
        .map_err(|e| anyhow!("{key}: cannot read {}: {e}", path.display()))?;
    match kind {
        Pem::Certificates => {
            let certs: std::result::Result<Vec<_>, _> =
                rustls_pemfile::certs(&mut pem.as_slice()).collect();
            match certs {
                Err(e) => Err(anyhow!(
                    "{key}: {} is not valid certificate PEM: {e}",
                    path.display()
                )),
                Ok(certs) if certs.is_empty() => {
                    Err(anyhow!("{key}: {} holds no certificates", path.display()))
                }
                Ok(_) => Ok(()),
            }
        }
        Pem::PrivateKey => match rustls_pemfile::private_key(&mut pem.as_slice()) {
            Err(e) => Err(anyhow!(
                "{key}: cannot parse the private key in {}: {e}",
                path.display()
            )),
            Ok(None) => Err(anyhow!("{key}: no private key in {}", path.display())),
            Ok(Some(_)) => Ok(()),
        },
        Pem::Crls => {
            let crls: std::result::Result<Vec<_>, _> =
                rustls_pemfile::crls(&mut pem.as_slice()).collect();
            match crls {
                Err(e) => Err(anyhow!("{key}: {} is not valid CRL PEM: {e}", path.display())),
                Ok(crls) if crls.is_empty() => {
                    Err(anyhow!("{key}: {} holds no CRL", path.display()))
                }
                Ok(_) => Ok(()),
            }
        }
    }
}

/// Refuse a DICOMweb backend `base_url` that is this gateway's own DICOMweb
/// listener: every request would come back to it until a pool ran dry.
///
/// Caught are the URL clients are given (`public_url`) and a local address —
/// loopback, `localhost`, the unspecified or the bound address — on the
/// listener's port with a path under its mount. Another port on the same host
/// is another server.
fn check_not_self(frontend: &DicomWebFrontendConfig, base_url: &str) -> Result<()> {
    let refuse = |why: &str| {
        Err(anyhow!(
            "[dicomweb] base_url {base_url:?} {why}: the gateway would send every \
             request back to itself. Point it at another DICOMweb server"
        ))
    };
    let lower = |u: &str| u.trim().trim_end_matches('/').to_ascii_lowercase();
    if let Some(public) = frontend.public_url.as_deref().map(lower).filter(|p| !p.is_empty()) {
        let base = lower(base_url);
        if base == public || base.starts_with(&format!("{public}/")) {
            return refuse("is under [frontend.dicomweb] public_url");
        }
    }
    let (Ok(url), Ok(bound)) = (reqwest::Url::parse(base_url.trim()), frontend.socket_addr()) else {
        return Ok(());
    };
    if url.port_or_known_default() != Some(bound.port()) {
        return Ok(());
    }
    let host = url.host_str().unwrap_or_default();
    let local = host.eq_ignore_ascii_case("localhost")
        || host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified() || ip == bound.ip());
    let mount = format!("/{}", frontend.path.trim().trim_matches('/'));
    let path = url.path().trim_end_matches('/');
    let under_mount = mount == "/" || path == mount || path.starts_with(&format!("{mount}/"));
    if local && under_mount {
        return refuse("is this gateway's own DICOMweb listener");
    }
    Ok(())
}

/// `[[frontend.scp.pipelines]]`: what can be checked without compiling the
/// scripts. They are compiled when the SCP builds the pipelines.
fn validate_pipelines(config: &Config) -> Result<()> {
    let scp = &config.frontend.scp;
    if scp.pipelines.is_empty() {
        return Ok(());
    }
    if config.frontend.mode == FrontendMode::DicomWeb {
        return Err(anyhow!(
            "[[frontend.scp.pipelines]] needs the DIMSE SCP: frontend.mode is \"dicom_web\""
        ));
    }
    for (i, p) in scp.pipelines.iter().enumerate() {
        let aet = p.ae_title.trim();
        let section = format!("[[frontend.scp.pipelines]] ae_title = {aet:?}");
        if aet.is_empty() || aet.len() > 16
            || !aet.chars().all(|c| c.is_ascii() && !c.is_ascii_control() && c != '\\')
        {
            return Err(anyhow!(
                "{section}: an AE title has 1 to 16 printable ASCII characters and no backslash"
            ));
        }
        if aet == scp.ae_title.trim() {
            return Err(anyhow!(
                "{section}: the pipeline AE title must differ from [frontend.scp] ae_title"
            ));
        }
        if scp.pipelines[..i].iter().any(|q| q.ae_title.trim() == aet) {
            return Err(anyhow!("{section}: used by more than one pipeline"));
        }
        if !p.script.is_file() {
            return Err(anyhow!("{section}: script {} is not a file", p.script.display()));
        }
        if let Some(dir) = &p.files
            && !dir.is_dir()
        {
            return Err(anyhow!("{section}: files {} is not a folder", dir.display()));
        }
    }
    Ok(())
}

/// Every reason this configuration could not start, reported one at a time.
///
/// The order of the checks decides which mistake is named first when there are several.
pub fn validate(config: &Config) -> Result<()> {
    check_extra_sop_classes(config)?;
    check_scp_services(config)?;
    check_shutdown_wait(config)?;
    validate_pipelines(config)?;
    validate_atna(config)?;
    check_backend_services(config)?;
    validate_fhir(config)?;
    check_frontend_mode(config)?;
    check_listeners(config)?;
    check_client_auth(config)?;
    check_tls_material(config)?;
    check_move_retrieval(config)?;
    check_backend_section(config)?;
    Ok(())
}

/// `extra_sop_classes` of both DIMSE sides hold UIDs.
fn check_extra_sop_classes(config: &Config) -> Result<()> {
    let extra_lists = std::iter::once(("frontend.scp", &config.frontend.scp.extra_sop_classes))
        .chain(config.dimse_client.as_ref().map(|dc| ("dimse_client", &dc.extra_sop_classes)));
    for (section, uids) in extra_lists {
        if let Some(bad) = uids.iter().find(|uid| !is_valid_uid(uid.trim())) {
            return Err(anyhow!("[{section}] extra_sop_classes: {bad:?} is not a valid UID"));
        }
    }
    Ok(())
}

/// The DIMSE listener has at least one service left.
fn check_scp_services(config: &Config) -> Result<()> {
    // An SCP without a single abstract syntax cannot negotiate at all: dicom-ul
    // fails the association before answering it.
    if config.frontend.mode != FrontendMode::DicomWeb
        && DimseService::ALL.iter().all(|s| !config.frontend.scp.service_enabled(*s))
    {
        return Err(anyhow!(
            "[frontend.scp] disabled_services disables every DIMSE service; \
             set frontend.mode to \"dicom_web\" instead"
        ));
    }
    Ok(())
}

/// The shutdown wait limit is one that can be meant.
fn check_shutdown_wait(config: &Config) -> Result<()> {
    let secs = config.frontend.scp.shutdown_wait_limit_secs;
    if secs > MAX_SHUTDOWN_WAIT_LIMIT_SECS {
        return Err(anyhow!(
            "[frontend.scp] shutdown_wait_limit_secs = {secs} is more than a day \
             ({MAX_SHUTDOWN_WAIT_LIMIT_SECS}): to wait as long as associations last, \
             set shutdown_wait_limit = false instead"
        ));
    }
    Ok(())
}

/// `[atna]`: the repository and its receiver, `enforce`, and the sender.
fn validate_atna(config: &Config) -> Result<()> {
    if let Some(repo) = config.audit_repository()
        && repo.max_message < AUDIT_MIN_MESSAGE
    {
        return Err(anyhow!(
            "[atna.repository] max_message = {} is below {AUDIT_MIN_MESSAGE}, the smallest \
             message size RFC 5425 requires a receiver to accept",
            repo.max_message
        ));
    }
    if let Some(repo) = config.audit_repository() {
        validate_audit_receiver(config, repo)?;
    }
    if config.atna.enforce {
        let refusals = atna_refusals(config);
        if !refusals.is_empty() {
            return Err(anyhow!(
                "[atna] enforce = true requires mutually authenticated TLS on every connection \
                 carrying patient data (IHE ITI-19):\n  - {}",
                refusals.join("\n  - ")
            ));
        }
    }
    if let Some(sender) = config.audit_sender() {
        if sender.host.trim().is_empty() {
            return Err(anyhow!("[atna.audit] host is required: the Audit Record Repository to send to"));
        }
        if sender.tls_client_cert.is_some() != sender.tls_client_key.is_some() {
            return Err(anyhow!("[atna.audit] tls_client_cert and tls_client_key go together"));
        }
    }
    Ok(())
}

/// `[dicomweb]` disables only services a backend has.
fn check_backend_services(config: &Config) -> Result<()> {
    if config.dicomweb.as_ref().is_some_and(|dw| !dw.service_enabled(DicomWebService::SendRs)) {
        return Err(anyhow!(
            "[dicomweb] disabled_services: \"send_rs\" is a frontend service; \
             disable it under [frontend.dicomweb]"
        ));
    }
    Ok(())
}

/// `[fhir]`: needs the archive, and an endpoint when it is remote.
fn validate_fhir(config: &Config) -> Result<()> {
    if config.fhir.is_some() && config.backend.mode != BackendMode::Archive {
        return Err(anyhow!(
            "[fhir] requires backend.mode = \"archive\""
        ));
    }
    if let Some(fhir) = &config.fhir
        && fhir.mode == FhirMode::Remote && fhir.endpoint.as_deref().unwrap_or("").is_empty() {
        return Err(anyhow!(
            "[fhir] mode = \"remote\" requires a non-empty endpoint"
        ));
    }
    Ok(())
}

/// The sections and the backend that `frontend.mode` needs.
fn check_frontend_mode(config: &Config) -> Result<()> {
    match config.frontend.mode {
        FrontendMode::DicomWeb => {
            if config.frontend.dicomweb.is_none() {
                return Err(anyhow!(
                    "frontend.mode = \"dicom_web\" requires a [frontend.dicomweb] section"
                ));
            }
            // Each backend's own section is checked below; a DICOMweb backend
            // is allowed for encoding translation (plan 30), but not one that
            // is this very listener.
            if config.backend.mode == BackendMode::DicomWeb
                && let (Some(frontend), Some(backend)) = (&config.frontend.dicomweb, &config.dicomweb)
            {
                check_not_self(frontend, &backend.base_url)?;
            }
        }
        FrontendMode::Dimse => {
            // [scp] has defaults so it is always present; validate backend below.
        }
        FrontendMode::Both => {
            if config.backend.mode != BackendMode::Archive {
                return Err(anyhow!(
                    "frontend.mode = \"both\" requires backend.mode = \"archive\""
                ));
            }
            if config.archive.is_none() {
                return Err(anyhow!(
                    "frontend.mode = \"both\" requires an [archive] section"
                ));
            }
            if config.frontend.dicomweb.is_none() {
                return Err(anyhow!(
                    "frontend.mode = \"both\" requires a [frontend.dicomweb] section"
                ));
            }
        }
    }
    Ok(())
}

/// Every listener has a usable address, and no two share a port.
///
/// All of this is checked here rather than only where the socket is
/// opened. It already stops the gateway starting; finding out at
/// that point is finding out with the old listener already down and the
/// editor that wrote the value long gone.
fn check_listeners(config: &Config) -> Result<()> {
    // The HTTP listener's address.
    if matches!(config.frontend.mode, FrontendMode::DicomWeb | FrontendMode::Both)
        && let Some(dicomweb) = config.frontend.dicomweb.as_ref()
    {
        dicomweb.socket_addr()?;
    }

    // The archive browser's.
    if let Some(archive) = config.archive_browser() {
        archive.browser_socket_addr()?;
    }

    // The SCP's. Empty, it is bound as ":11112", which resolves to nothing.
    if config.frontend.mode != FrontendMode::DicomWeb
        && config.frontend.scp.host.trim().is_empty()
    {
        return Err(anyhow!(
            "[frontend.scp] host is empty: give it an address to listen on, \
             e.g. \"0.0.0.0\" for every interface"
        ));
    }

    // Two listeners on one port. The second to bind gets EADDRINUSE, and which
    // one that is depends on start order — so the symptom is one of the
    // gateway's ports missing, not an obviously wrong number in the file.
    let listeners = claimed_listeners(config);
    for (i, first) in listeners.iter().enumerate() {
        if let Some(second) = listeners[i + 1..].iter().find(|l| first.collides_with(l)) {
            return Err(anyhow!(
                "{} and {} both listen on port {}: only one of them can bind it",
                first.what,
                second.what,
                first.port
            ));
        }
    }
    Ok(())
}

/// Client-certificate authentication has everything it needs.
fn check_client_auth(config: &Config) -> Result<()> {
    // Frontend client-certificate authentication (mTLS) — fail closed: a
    // misconfigured client-auth setup must never degrade to an
    // unauthenticated listener.
    for (key, mode, tls_enabled) in [
        (
            "tls_client_auth_dimse",
            config.frontend.tls_client_auth_dimse,
            config.frontend.dimse_tls_enabled(),
        ),
        (
            "tls_client_auth_dicomweb",
            config.frontend.tls_client_auth_dicomweb,
            config.frontend.dicomweb_tls_enabled(),
        ),
    ] {
        if !mode.enabled() {
            continue;
        }
        if config.frontend.tls_client_ca.is_none() {
            return Err(anyhow!(
                "frontend.{key} = \"{}\" requires frontend.tls_client_ca",
                mode.as_str()
            ));
        }
        if config.frontend.tls_cert.is_none() || config.frontend.tls_key.is_none() {
            return Err(anyhow!(
                "frontend.{key} = \"{}\" requires frontend.tls_cert and frontend.tls_key",
                mode.as_str()
            ));
        }
        if !tls_enabled {
            return Err(anyhow!(
                "frontend.{key} = \"{}\" requires TLS to be enabled for that listener",
                mode.as_str()
            ));
        }
    }
    Ok(())
}

/// Certificates and keys that are read while the gateway starts can be read.
///
/// A certificate that cannot be read stops the listener that reads it, and
/// with it the gateway. Material that is merely *absent* does not: the
/// listener says so and serves plaintext, which is why only configured
/// paths are checked here.
fn check_tls_material(config: &Config) -> Result<()> {
    let dimse_listener = config.frontend.mode != FrontendMode::DicomWeb;
    let dicomweb_listener = config.frontend.mode != FrontendMode::Dimse;

    let frontend_tls_active = (dimse_listener && config.frontend.dimse_tls_enabled())
        || (dicomweb_listener && config.frontend.dicomweb_tls_enabled());
    if frontend_tls_active
        && let (Some(cert), Some(key)) = (&config.frontend.tls_cert, &config.frontend.tls_key)
    {
        check_pem(cert, Pem::Certificates, "[frontend] tls_cert")?;
        check_pem(key, Pem::PrivateKey, "[frontend] tls_key")?;
    }

    let client_auth_active = (dimse_listener && config.frontend.tls_client_auth_dimse.enabled())
        || (dicomweb_listener && config.frontend.tls_client_auth_dicomweb.enabled());
    if client_auth_active
        && let Some(ca) = &config.frontend.tls_client_ca
    {
        check_pem(ca, Pem::Certificates, "[frontend] tls_client_ca")?;
    }
    if client_auth_active
        && let Some(crl) = &config.frontend.tls_crl
    {
        check_pem(crl, Pem::Crls, "[frontend] tls_crl")?;
    }

    // The DICOMweb backend builds its HTTP client — and reads these — while
    // the gateway starts, unlike the DIMSE backend, which reads its own at the
    // first connection.
    if config.backend.mode == BackendMode::DicomWeb
        && let Some(dicomweb) = config.dicomweb.as_ref()
        && dicomweb.use_tls_enabled()
    {
        if let Some(ca) = &dicomweb.tls_ca_cert {
            check_pem(ca, Pem::Certificates, "[dicomweb] tls_ca_cert")?;
        }
        if let Some(cert) = &dicomweb.tls_client_cert {
            check_pem(cert, Pem::Certificates, "[dicomweb] tls_client_cert")?;
        }
        if let Some(key) = &dicomweb.tls_client_key {
            check_pem(key, Pem::PrivateKey, "[dicomweb] tls_client_key")?;
        }
    }
    Ok(())
}

/// What retrieving by C-MOVE needs to receive the instances.
fn check_move_retrieval(config: &Config) -> Result<()> {
    // Retrieving by C-MOVE means the PACS sends the study to a listener of the
    // gateway's own, which it has to be able to name and open. Both of these
    // stop the backend being built at all, so neither is a warning.
    if let Some(dimse) = config.dimse_client.as_ref()
        && dimse.effective_retrieve_method() == Some(RetrieveMethod::CMove)
    {
        // Two ways to end up here, and an operator who never chose C-MOVE
        // deserves to be told which one this is.
        let why = if dimse.retrieve_method == RetrieveMethod::CMove {
            "retrieve_method = \"c_move\""
        } else {
            "c_get is disabled, so retrieves use C-MOVE, which"
        };
        match dimse.move_aet.as_deref().map(str::trim) {
            None | Some("") => {
                return Err(anyhow!(
                    "[dimse_client] {why} requires move_aet: the AE title the \
                     PACS sends the instances back to"
                ));
            }
            Some(aet) if dimse.move_listener_port().is_none() => {
                return Err(anyhow!(
                    "[dimse_client] {why} requires move_port, unless move_aet \
                     encodes it as RET<port> (move_aet is {aet:?})"
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// The section that `backend.mode` needs.
fn check_backend_section(config: &Config) -> Result<()> {
    match config.backend.mode {
        BackendMode::DicomWeb => {
            if config.dicomweb.is_none() {
                return Err(anyhow!(
                    "backend.mode = \"dicom_web\" requires a [dicomweb] section"
                ));
            }
        }
        BackendMode::Archive => {
            if config.archive.is_none() {
                return Err(anyhow!(
                    "backend.mode = \"archive\" requires an [archive] section"
                ));
            }
        }
        BackendMode::Dimse => {
            if config.dimse_client.is_none() {
                return Err(anyhow!(
                    "backend.mode = \"dimse\" requires a [dimse_client] section"
                ));
            }
        }
    }
    Ok(())
}
