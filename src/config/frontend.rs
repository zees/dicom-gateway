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
//! `[frontend]`: the listeners, the DIMSE SCP with its pipelines, the DICOMweb server and
//! the C-MOVE destinations.

use super::{
    default_max_associations, default_max_pdu, default_true, DicomWebService, DimseService, FrontendEncoding,
};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrontendMode {
    #[default]
    Dimse,
    DicomWeb,
    /// Run both DIMSE SCP and DICOMWeb HTTP frontends simultaneously.
    /// Only valid with backend.mode = "archive".
    Both,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrontendTlsVersionMode {
    #[serde(rename = "tls_1_3")]
    #[default]
    Tls13,
    #[serde(rename = "tls_1_3_with_fallback_1_2")]
    Tls13WithFallback12,
    #[serde(rename = "tls_1_2")]
    Tls12,
}

static FRONTEND_TLS_PROTOCOLS_TLS13: [&rustls::SupportedProtocolVersion; 1] =
    [&rustls::version::TLS13];
static FRONTEND_TLS_PROTOCOLS_TLS13_FALLBACK_TLS12: [&rustls::SupportedProtocolVersion; 2] =
    [&rustls::version::TLS13, &rustls::version::TLS12];
static FRONTEND_TLS_PROTOCOLS_TLS12: [&rustls::SupportedProtocolVersion; 1] =
    [&rustls::version::TLS12];

impl FrontendTlsVersionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FrontendTlsVersionMode::Tls13 => "tls_1_3",
            FrontendTlsVersionMode::Tls13WithFallback12 => "tls_1_3_with_fallback_1_2",
            FrontendTlsVersionMode::Tls12 => "tls_1_2",
        }
    }

    pub fn protocol_versions(self) -> &'static [&'static rustls::SupportedProtocolVersion] {
        match self {
            FrontendTlsVersionMode::Tls13 => &FRONTEND_TLS_PROTOCOLS_TLS13,
            FrontendTlsVersionMode::Tls13WithFallback12 => {
                &FRONTEND_TLS_PROTOCOLS_TLS13_FALLBACK_TLS12
            }
            FrontendTlsVersionMode::Tls12 => &FRONTEND_TLS_PROTOCOLS_TLS12,
        }
    }
}

/// Client-certificate authentication (mTLS) mode for a frontend listener.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FrontendClientAuthMode {
    /// No CertificateRequest is sent; clients are not authenticated.
    #[default]
    Off,
    /// A certificate is requested and verified against `tls_client_ca` when
    /// presented, but connections without one are still accepted. Intended
    /// for migration windows and mixed client populations.
    Optional,
    /// The handshake is rejected unless the client presents a certificate
    /// that verifies against `tls_client_ca`.
    Required,
}

impl FrontendClientAuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            FrontendClientAuthMode::Off => "off",
            FrontendClientAuthMode::Optional => "optional",
            FrontendClientAuthMode::Required => "required",
        }
    }

    pub fn enabled(self) -> bool {
        self != FrontendClientAuthMode::Off
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct FrontendConfig {
    #[serde(default)]
    pub mode: FrontendMode,
    /// DIMSE SCP listener settings — used when mode = "dimse" or "both".
    #[serde(default)]
    pub scp: ScpConfig,
    pub dicomweb: Option<DicomWebFrontendConfig>,
    /// Path to the PEM-encoded TLS certificate chain.
    /// When both `tls_cert` and `tls_key` are set, both the DICOMWeb HTTPS
    /// listener and the DICOM SCP use TLS with this certificate.
    pub tls_cert: Option<PathBuf>,
    /// Path to the PEM-encoded private key matching `tls_cert`.
    pub tls_key: Option<PathBuf>,
    /// TLS protocol versions for frontend listeners sharing `tls_cert`/`tls_key`.
    ///
    /// Defaults to `tls_1_3` when omitted.
    #[serde(default)]
    pub tls_version_mode: FrontendTlsVersionMode,
    /// Explicitly enable TLS for the DIMSE frontend.
    ///
    /// If omitted, TLS is considered enabled when both `tls_cert` and
    /// `tls_key` are present (backward-compatible behavior).
    pub tls_dimse_enabled: Option<bool>,
    /// Explicitly enable TLS for the DICOMWeb frontend.
    ///
    /// If omitted, TLS is considered enabled when both `tls_cert` and
    /// `tls_key` are present (backward-compatible behavior).
    pub tls_dicomweb_enabled: Option<bool>,
    /// PEM bundle of CA certificate(s) that inbound client certificates are
    /// verified against. Shared between both frontend listeners, like
    /// `tls_cert`/`tls_key`. Required when either `tls_client_auth_*` mode
    /// is not `off`.
    pub tls_client_ca: Option<PathBuf>,
    /// PEM certificate revocation list(s) checked for inbound client
    /// certificates. Written by client onboarding when the gateway CA is
    /// created; a revoked client is refused at the handshake.
    pub tls_crl: Option<PathBuf>,
    /// Client-certificate authentication mode for the DIMSE frontend.
    #[serde(default)]
    pub tls_client_auth_dimse: FrontendClientAuthMode,
    /// Client-certificate authentication mode for the DICOMWeb frontend.
    #[serde(default)]
    pub tls_client_auth_dicomweb: FrontendClientAuthMode,
}

impl FrontendConfig {
    fn tls_material_present(&self) -> bool {
        matches!((&self.tls_cert, &self.tls_key), (Some(_), Some(_)))
    }

    pub fn dimse_tls_enabled(&self) -> bool {
        self.tls_dimse_enabled
            .unwrap_or_else(|| self.tls_material_present())
    }

    pub fn dicomweb_tls_enabled(&self) -> bool {
        self.tls_dicomweb_enabled
            .unwrap_or_else(|| self.tls_material_present())
    }

    pub fn tls_protocol_versions(&self) -> &'static [&'static rustls::SupportedProtocolVersion] {
        self.tls_version_mode.protocol_versions()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct DicomWebFrontendConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default = "default_dicomweb_path")]
    pub path: String,
    /// How long to keep a completed SEND-RS transaction visible for polling (seconds).
    /// After this TTL the GET endpoint returns 410 Gone.  Default: 3600.
    #[serde(default = "default_send_request_ttl_secs")]
    pub send_request_ttl_secs: u64,
    /// Maximum HTTP requests handled concurrently. Requests beyond the cap are
    /// answered `503 Service Unavailable` with a `Retry-After` header rather
    /// than queued, so a client learns to back off instead of piling work onto
    /// the (much smaller) backend connection pool. `0` disables the cap.
    #[serde(default = "default_max_concurrent_requests")]
    pub max_concurrent_requests: usize,
    /// Maximum concurrent HTTP requests from a single client IP. When omitted
    /// the cap is *elastic*: `max_concurrent_requests` divided by the number of
    /// clients actually connected, so a lone client may use the whole budget
    /// and only gives ground when another client appears. Set a number for a
    /// fixed ceiling, or `0` to disable the per-client cap.
    #[serde(default)]
    pub max_concurrent_requests_per_client: Option<usize>,
    /// Services this frontend does not offer. Their routes are not registered,
    /// so a request for one is answered as by a server without it: 404, or 405
    /// where another method shares the path. OPTIONS and the capabilities
    /// document leave them out.
    #[serde(default)]
    pub disabled_services: Vec<DicomWebService>,
    /// The URL clients reach this DICOMweb service at, mount path included
    /// (e.g. `https://pacs.example.org/dicomweb`). `BulkDataURI`s in WADO-RS
    /// `/metadata` are built on it. Needed behind a reverse proxy; without it
    /// they are built from the listener's scheme and the request's `Host`.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Origins allowed to call the DICOMweb routes from a browser (CORS),
    /// e.g. `["http://localhost:3000"]` for an OHIF viewer on its own port.
    /// Only listed origins are answered; there is no wildcard. Empty (the
    /// default) sends no CORS headers at all.
    #[serde(default)]
    pub cors_allowed_origins: Vec<String>,
    /// `"both"` (the default), `"binary"` or `"json"`: see [`FrontendEncoding`].
    #[serde(default)]
    pub encoding: FrontendEncoding,
}

impl DicomWebFrontendConfig {
    pub fn service_enabled(&self, service: DicomWebService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// Parsed listen address, or why it cannot be one.
    ///
    /// The server binds what this returns, and [`validate()`](super::validate()) asks the same
    /// question before a file is written, so an address that would only fail
    /// at startup — with the listener already down and the editor gone — is
    /// refused while it is still being edited.
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr> {
        let addr = self.bind_addr.trim();
        if addr.is_empty() {
            return Err(anyhow!(
                "[frontend.dicomweb] bind_addr is empty: give it an address and \
                 port, e.g. \"0.0.0.0:8080\""
            ));
        }
        addr.parse().map_err(|e| {
            anyhow!(
                "[frontend.dicomweb] bind_addr {:?} is not an address:port ({e}), \
                 e.g. \"0.0.0.0:8080\"",
                self.bind_addr
            )
        })
    }

    /// Global in-flight request cap, or `None` when disabled.
    pub fn request_limit(&self) -> Option<usize> {
        (self.max_concurrent_requests > 0).then_some(self.max_concurrent_requests)
    }

    /// Per-client in-flight request cap. `None` when there is no global cap to
    /// subdivide — a per-client cap without a global one is meaningless against
    /// many clients.
    pub fn per_client_cap(&self) -> Option<PeerCap> {
        let global = self.request_limit()?;
        Some(match self.max_concurrent_requests_per_client {
            Some(0) => PeerCap::Unlimited,
            Some(n) => PeerCap::Fixed(n),
            None => PeerCap::Elastic { total: global },
        })
    }
}

fn default_send_request_ttl_secs() -> u64 { 3600 }
fn default_max_concurrent_requests() -> usize { 100 }

/// How much of the global pool a single peer may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerCap {
    /// Divide the pool between the peers actually using it: a lone peer may
    /// take all of it, and only yields ground when another peer appears.
    ///
    /// This is the default because the alternative — a fixed fraction — makes
    /// the *common* case (one client, working alone) slower in order to
    /// protect against a case that may never occur. Real DICOM clients open
    /// one association per image and fan out a whole series at once; a fixed
    /// quarter-share rejects most of that burst even on an otherwise idle
    /// gateway.
    Elastic { total: usize },
    /// A fixed ceiling regardless of how many peers are active.
    Fixed(usize),
    /// No per-peer cap; only the global limit applies.
    Unlimited,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScpConfig {
    #[serde(default = "default_ae_title")]
    pub ae_title: String,
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_max_pdu")]
    pub max_pdu_length: u32,
    #[serde(default = "default_max_associations")]
    pub max_associations: usize,
    /// Maximum concurrent associations from a single peer IP.
    ///
    /// Without a per-peer cap one noisy caller can consume the whole
    /// `max_associations` pool and starve every other AE. When omitted the cap
    /// is *elastic*: `max_associations` divided by the number of peers actually
    /// connected, so a lone caller may use the whole pool and only gives ground
    /// when another peer appears. Set a number for a fixed ceiling, or `0` to
    /// disable the per-peer cap entirely.
    #[serde(default)]
    pub max_associations_per_peer: Option<usize>,
    /// Tear down an association after this many seconds without any inbound
    /// data, or with a write to the peer making no progress (it stopped reading). Guards the association slot against peers that connect and go
    /// silent — the slot is held for the association's whole lifetime, so an
    /// idle association is an indefinitely leaked slot. `0` disables the
    /// timeout. Default: 300.
    #[serde(default = "default_scp_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// On a stop or restart the SCP stops accepting and waits for open
    /// associations to end. `true`: once `shutdown_wait_limit_secs`
    /// have passed, close the ones still open and carry on, so a restart for a
    /// renewed certificate always happens. `false`: wait as long as they last.
    /// Default: true.
    #[serde(default = "default_true")]
    pub shutdown_wait_limit: bool,
    /// The limit for `shutdown_wait_limit`, in seconds. `0` closes open
    /// associations at once. Default: 900 (15 minutes); at most
    /// [`MAX_SHUTDOWN_WAIT_LIMIT_SECS`].
    #[serde(default = "default_scp_shutdown_wait_limit_secs")]
    pub shutdown_wait_limit_secs: u64,
    /// Abstract syntaxes accepted on top of the built-in set — typically
    /// private (vendor) storage SOP Class UIDs.
    #[serde(default)]
    pub extra_sop_classes: Vec<String>,
    /// Accept every abstract syntax a peer proposes, listed or not. Services
    /// the gateway does not implement are then refused at DIMSE level instead
    /// of at negotiation. Default: false.
    #[serde(default)]
    pub accept_unknown_sop_classes: bool,
    /// Parallel C-STORE associations a C-MOVE opens to its destination.
    /// Extra associations open only while instances queue up, so a small move
    /// still uses one. `[[move_destinations]] max_associations` overrides it
    /// per destination. `0` behaves as `1`. Default: 5.
    #[serde(default = "default_cmove_associations")]
    pub cmove_associations: usize,
    /// Services this SCP does not provide. Their abstract syntaxes are not
    /// accepted at negotiation — the storage classes stay while C-GET needs
    /// them for its sub-operations — and a request that reaches the SCP anyway
    /// is refused with 0122H (SOP Class not supported).
    #[serde(default)]
    pub disabled_services: Vec<DimseService>,
    /// Scripted pipelines (plan 33): extra called AE titles whose instances
    /// run through a script on their way to the backend. Associations to any
    /// other AE title are not affected.
    #[serde(default)]
    pub pipelines: Vec<PipelineConfig>,
}

/// One `[[frontend.scp.pipelines]]` entry.
#[derive(Debug, Clone, Deserialize)]
pub struct PipelineConfig {
    /// The called AE title that selects this pipeline.
    pub ae_title: String,
    /// The Rhai script with the pipeline's hooks.
    pub script: PathBuf,
    /// The only folder the script may read files from (`load`).
    #[serde(default)]
    pub files: Option<PathBuf>,
    /// Handed to the script as `ctx.params`, as written.
    #[serde(default)]
    pub params: toml::Table,
}

impl Default for ScpConfig {
    fn default() -> Self {
        Self {
            ae_title: default_ae_title(),
            host: default_host(),
            port: default_port(),
            max_pdu_length: default_max_pdu(),
            max_associations: default_max_associations(),
            max_associations_per_peer: None,
            idle_timeout_secs: default_scp_idle_timeout_secs(),
            shutdown_wait_limit: true,
            shutdown_wait_limit_secs: default_scp_shutdown_wait_limit_secs(),
            extra_sop_classes: Vec::new(),
            accept_unknown_sop_classes: false,
            cmove_associations: default_cmove_associations(),
            disabled_services: Vec::new(),
            pipelines: Vec::new(),
        }
    }
}

impl ScpConfig {
    pub fn service_enabled(&self, service: DimseService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// Per-peer association cap actually enforced.
    pub fn peer_cap(&self) -> PeerCap {
        match self.max_associations_per_peer {
            Some(0) => PeerCap::Unlimited,
            Some(n) => PeerCap::Fixed(n),
            None => PeerCap::Elastic { total: self.max_associations },
        }
    }

    /// Inbound inactivity timeout, or `None` when disabled.
    pub fn idle_timeout(&self) -> Option<std::time::Duration> {
        (self.idle_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.idle_timeout_secs))
    }

    /// How long a stop or restart waits for open associations before closing
    /// them, or `None` to wait as long as they last.
    pub fn shutdown_wait_limit(&self) -> Option<std::time::Duration> {
        self.shutdown_wait_limit
            .then(|| std::time::Duration::from_secs(self.shutdown_wait_limit_secs))
    }
}

/// A named C-MOVE destination: maps an AE title to the host/port the gateway
/// connects to for C-STORE sub-operations, and optionally to a STOW-RS URL for
/// the Alternative Sub-operation Mechanism (Supplement 248, C.4.2.3.1.1).
///
/// At least one of (`host` + `port`) or `send_rs_url` must be present.
/// When both are configured, the gateway gains mixed-mechanism capability:
/// it can deliver via C-STORE, via STOW-RS, or retry a failed sub-operation
/// using the other transport.
#[derive(Debug, Clone, Deserialize)]
pub struct MoveDestinationConfig {
    /// AE title of the move destination (matched against the MoveDestination field of C-MOVE-RQ).
    pub ae_title: String,
    /// DIMSE host — required for C-STORE sub-operations.
    pub host: Option<String>,
    /// DIMSE port — required for C-STORE sub-operations.
    pub port: Option<u16>,
    /// STOW-RS base URL of the destination for the Alternative Sub-operation
    /// Mechanism or C-MOVE Proxy Option (Supplement 248, C.4.2.3.1.1 / C.4.2.3.1.2).
    /// When set, the gateway may deliver via STOW-RS instead of (or in addition to) C-STORE.
    pub send_rs_url: Option<String>,
    /// SNI hostname for DICOM-TLS. When set, an encrypted connection is used.
    pub tls_server_name: Option<String>,
    /// Custom CA certificate (PEM) to verify the destination. Defaults to OS trust store.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// Parallel C-STORE associations to this destination, overriding
    /// `[frontend.scp] cmove_associations`.
    #[serde(default)]
    pub max_associations: Option<usize>,
}

/// Parallel C-STORE associations a C-MOVE may open to `dest`: its own
/// `max_associations`, else the SCP-wide `cmove_associations`, at least 1.
pub fn cmove_associations(scp: &ScpConfig, dest: &MoveDestinationConfig) -> usize {
    dest.max_associations.unwrap_or(scp.cmove_associations).max(1)
}

fn default_ae_title() -> String { "DICOM-GATEWAY".to_string() }
fn default_host() -> String { "0.0.0.0".to_string() }
fn default_port() -> u16 { 11112 }
fn default_cmove_associations() -> usize { 5 }
fn default_scp_idle_timeout_secs() -> u64 { 300 }
fn default_scp_shutdown_wait_limit_secs() -> u64 { 900 }
/// The longest `shutdown_wait_limit_secs`: a day. Whoever wants to wait longer
/// wants no limit, which has its own setting.
pub const MAX_SHUTDOWN_WAIT_LIMIT_SECS: u64 = 24 * 60 * 60;
fn default_bind_addr() -> String { "0.0.0.0:8080".to_string() }
fn default_dicomweb_path() -> String { "/dicomweb".to_string() }
