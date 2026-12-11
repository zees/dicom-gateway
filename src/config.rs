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
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

// ── Frontend ──────────────────────────────────────────────────────────────────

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

// ── Service switches ──────────────────────────────────────────────────────────
//
// Each DIMSE and DICOMweb interface can have individual services switched off,
// so that a scenario — a PACS without C-GET, an archive that cannot take
// STOW-RS — can be reproduced without another server. Kept as lists of what is
// *disabled*: everything is on unless named, and a service added later is on
// for existing configurations.

/// A DIMSE service, as named in `disabled_services` of `[frontend.scp]` and
/// `[dimse_client]`.
// The C- is the service's name, not a prefix.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DimseService {
    CEcho,
    CFind,
    CGet,
    CMove,
    CStore,
}

impl DimseService {
    pub const ALL: [DimseService; 5] = [
        DimseService::CEcho,
        DimseService::CFind,
        DimseService::CGet,
        DimseService::CMove,
        DimseService::CStore,
    ];

    /// Identifier in the configuration file.
    pub fn id(self) -> &'static str {
        match self {
            DimseService::CEcho => "c_echo",
            DimseService::CFind => "c_find",
            DimseService::CGet => "c_get",
            DimseService::CMove => "c_move",
            DimseService::CStore => "c_store",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DimseService::CEcho => "C-ECHO",
            DimseService::CFind => "C-FIND",
            DimseService::CGet => "C-GET",
            DimseService::CMove => "C-MOVE",
            DimseService::CStore => "C-STORE",
        }
    }
}

/// Which instance encodings the DICOMweb frontend serves and accepts
/// (`[frontend.dicomweb] encoding`). QIDO-RS is JSON whatever this says.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrontendEncoding {
    /// Part-10 and DICOM JSON alike.
    #[default]
    Both,
    /// Part-10 only: WADO-RS instance retrieve and binary STOW-RS. Metadata,
    /// bulk data and frames are not offered, and a JSON STOW-RS is refused.
    Binary,
    /// DICOM JSON only: metadata, bulk data, frames and JSON STOW-RS. A
    /// WADO-RS instance retrieve is answered 406, a binary STOW-RS 415.
    Json,
}

impl FrontendEncoding {
    pub const ALL: [FrontendEncoding; 3] = [Self::Both, Self::Binary, Self::Json];

    pub fn id(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Binary => "binary",
            Self::Json => "json",
        }
    }

    pub fn binary(self) -> bool {
        self != Self::Json
    }

    pub fn json(self) -> bool {
        self != Self::Binary
    }
}

/// How the gateway exchanges instances with a DICOMweb backend
/// (`[dicomweb] encoding`).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendEncoding {
    /// WADO-RS and STOW-RS with Part-10 parts, byte for byte.
    #[default]
    Binary,
    /// WADO-RS metadata plus bulk data, and JSON STOW-RS. Each instance is
    /// converted between DICOM JSON and Part-10 on the way, which is not
    /// byte-identical: DS/IS formatting and the character set change.
    Json,
}

impl BackendEncoding {
    pub const ALL: [BackendEncoding; 2] = [Self::Binary, Self::Json];

    pub fn id(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Json => "json",
        }
    }
}

/// A DICOMweb service, as named in `disabled_services` of `[frontend.dicomweb]`
/// and `[dicomweb]`. SEND-RS is a frontend service only.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DicomWebService {
    Qido,
    Wado,
    Stow,
    SendRs,
}

impl DicomWebService {
    /// Every service the DICOMweb frontend offers.
    pub const FRONTEND: [DicomWebService; 4] = [
        DicomWebService::Qido,
        DicomWebService::Wado,
        DicomWebService::Stow,
        DicomWebService::SendRs,
    ];
    /// Every service the DICOMweb backend uses.
    pub const BACKEND: [DicomWebService; 3] =
        [DicomWebService::Qido, DicomWebService::Wado, DicomWebService::Stow];

    /// Identifier in the configuration file.
    pub fn id(self) -> &'static str {
        match self {
            DicomWebService::Qido => "qido",
            DicomWebService::Wado => "wado",
            DicomWebService::Stow => "stow",
            DicomWebService::SendRs => "send_rs",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DicomWebService::Qido => "QIDO-RS",
            DicomWebService::Wado => "WADO-RS",
            DicomWebService::Stow => "STOW-RS",
            DicomWebService::SendRs => "SEND-RS",
        }
    }
}

/// Labels of the disabled services, for the startup log; `None` when all are on.
pub fn disabled_labels<T: Copy>(disabled: &[T], label: fn(T) -> &'static str) -> Option<String> {
    (!disabled.is_empty())
        .then(|| disabled.iter().map(|s| label(*s)).collect::<Vec<_>>().join(", "))
}

fn default_fhir_path() -> String { "/fhir".to_string() }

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
    /// The server binds what this returns, and [`validate`] asks the same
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

// ── Backend ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    DicomWeb,
    #[default]
    Archive,
    Dimse,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BackendConfig {
    #[serde(default)]
    pub mode: BackendMode,
}

// ── FHIR ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FhirMode {
    /// Serve FHIR R4 Patient / ImagingStudy resources locally (the gateway acts
    /// as a FHIR server).  Requires a DICOMweb HTTP frontend.
    #[default]
    Local,
    /// Push Patient / ImagingStudy to an external (remote) FHIR R4 server on
    /// every ingest event.
    Remote,
}

/// OAuth 2.0 client-credentials config for the remote FHIR destination.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct FhirOAuthConfig {
    pub token_endpoint: String,
    pub client_id: String,
    pub client_secret: String,
    /// Path to a PEM CA certificate to trust for the OAuth token endpoint.
    /// Only needed when the OAuth server uses a custom/self-signed CA.
    pub tls_ca_cert: Option<PathBuf>,
}

/// Unified FHIR configuration.  Only active when `backend.mode = "archive"`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FhirConfig {
    #[serde(default)]
    pub mode: FhirMode,
    /// Mount path for the local FHIR server (mode = "local").
    #[serde(default = "default_fhir_path")]
    pub path: String,
    /// DICOMweb base URL embedded in ImagingStudy.endpoint (mode = "local").
    pub dicomweb_endpoint_url: Option<String>,
    /// Base URL of the external FHIR server (mode = "remote").
    pub endpoint: Option<String>,
    /// Path to a PEM CA certificate to trust for the remote FHIR endpoint.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS towards the remote FHIR endpoint.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// OAuth 2.0 client-credentials for the remote destination (mode = "remote").
    pub oauth: Option<FhirOAuthConfig>,
}

// ── ATNA ──────────────────────────────────────────────────────────────────────

/// IHE ATNA audit trail (plans 43 and 44).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AtnaConfig {
    /// ITI-19 strict mode: refuse a configuration in which any connection
    /// carrying PHI is not mutually authenticated TLS ([`atna_refusals`]).
    #[serde(default)]
    pub enforce: bool,
    /// `AuditSourceID` of every audit message. Defaults to `name`, else the
    /// host name.
    pub audit_source_id: Option<String>,
    /// `AuditEnterpriseSiteID`, e.g. the hospital's name.
    pub enterprise_site_id: Option<String>,
    /// The audit record repository inside the gateway.
    pub repository: Option<AuditRepositoryConfig>,
    /// A remote Audit Record Repository every message is sent to (ITI-20).
    pub audit: Option<AuditSenderConfig>,
}

/// How audit messages reach a remote ARR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditTransport {
    /// Syslog over TLS, RFC 5425.
    #[default]
    Tls,
    /// Syslog over UDP, RFC 5426: neither authenticated nor encrypted.
    Udp,
}

impl AuditTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditTransport::Tls => "tls",
            AuditTransport::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuditSenderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    /// Defaults to 6514 for TLS (RFC 5425) and 514 for UDP (RFC 5426).
    pub port: Option<u16>,
    #[serde(default)]
    pub transport: AuditTransport,
    /// CA (or the ARR's own certificate) to trust; without it the OS store.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate for mutual TLS; defaults to `[frontend] tls_cert`.
    pub tls_client_cert: Option<PathBuf>,
    /// Defaults to `[frontend] tls_key`.
    pub tls_client_key: Option<PathBuf>,
    /// Where messages wait until the ARR has them. Defaults to
    /// `audit/<instance>-spool` next to the config.
    pub spool_dir: Option<PathBuf>,
    /// Spool size beyond which new messages are dropped (and counted).
    #[serde(default = "default_audit_spool_max_bytes")]
    pub spool_max_bytes: u64,
}

impl AuditSenderConfig {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.transport {
            AuditTransport::Tls => 6514,
            AuditTransport::Udp => 514,
        })
    }
}

fn default_audit_spool_max_bytes() -> u64 { 100 * 1024 * 1024 }

#[derive(Debug, Clone, Deserialize)]
pub struct AuditRepositoryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// SQLite file. Defaults to `audit/<instance>.db` next to the config, so
    /// instances sharing a folder keep separate logs.
    pub db: Option<PathBuf>,
    /// Longest message stored whole, in bytes; longer ones are stored
    /// truncated and flagged.
    #[serde(default = "default_audit_max_message")]
    pub max_message: usize,
    /// Days a record is kept; `0` keeps everything. Six years by default, a
    /// common regulatory minimum (plan 44 open decision 2).
    #[serde(default = "default_audit_retain_days")]
    pub retain_days: u64,
    /// Receive other systems' audit messages (ITI-20) as syslog over TLS,
    /// RFC 5425, e.g. `"0.0.0.0:6514"`. Uses the `[frontend]` certificate and
    /// requires a client certificate verified against `[frontend]
    /// tls_client_ca` (plan 44 part B).
    pub listen_tls: Option<String>,
    /// Receive them as syslog over UDP, RFC 5426, e.g. `"0.0.0.0:514"`:
    /// neither encrypted nor authenticated.
    pub listen_udp: Option<String>,
    /// Senders accepted on both listeners, as `address/prefix` or a single
    /// address. Empty accepts every sender (TLS still needs a certificate).
    #[serde(default)]
    pub allowed_networks: Vec<String>,
}

impl AuditRepositoryConfig {
    /// `listen_tls`, parsed; `validate` has checked it.
    pub fn listen_tls_addr(&self) -> Result<Option<SocketAddr>> {
        parse_listen(&self.listen_tls, "listen_tls")
    }

    pub fn listen_udp_addr(&self) -> Result<Option<SocketAddr>> {
        parse_listen(&self.listen_udp, "listen_udp")
    }

    pub fn networks(&self) -> Result<Vec<IpNetwork>> {
        self.allowed_networks
            .iter()
            .map(|n| n.parse().map_err(|e| anyhow!("[atna.repository] allowed_networks: {e}")))
            .collect()
    }

    /// Whether this repository receives messages from other systems.
    pub fn receives(&self) -> bool {
        self.listen_tls.is_some() || self.listen_udp.is_some()
    }
}

fn parse_listen(value: &Option<String>, key: &str) -> Result<Option<SocketAddr>> {
    value
        .as_deref()
        .map(|v| {
            v.trim()
                .parse()
                .map_err(|_| anyhow!("[atna.repository] {key} = {v:?} is not an address and port, e.g. \"0.0.0.0:6514\""))
        })
        .transpose()
}

/// An IP network, `10.20.0.0/16`, or a single address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNetwork {
    addr: IpAddr,
    prefix: u8,
}

impl IpNetwork {
    /// Whether `ip` is in this network; an IPv4-mapped IPv6 address counts
    /// as the IPv4 address it maps.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl std::str::FromStr for IpNetwork {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| format!("{s:?} is not an address or a network like 10.20.0.0/16"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().ok().filter(|&p| p <= max).ok_or_else(|| format!("{s:?}: the prefix must be 0 to {max}"))?,
            None => max,
        };
        Ok(IpNetwork { addr, prefix })
    }
}

fn default_audit_max_message() -> usize { 65536 }
fn default_audit_retain_days() -> u64 { 2190 }

/// RFC 5425 requires a receiver to accept messages of at least this size.
pub const AUDIT_MIN_MESSAGE: usize = 2048;

// ── Top-level config ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// A human name for this instance, shown on its web pages next to the
    /// configuration file name. Top-level, so it has to precede every table.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub frontend: FrontendConfig,
    #[serde(default)]
    pub backend: BackendConfig,
    /// DICOMWeb client backend (QIDO/WADO/STOW).
    pub dicomweb: Option<DicomWebConfig>,
    /// Local archive backend.
    pub archive: Option<ArchiveConfig>,
    /// DIMSE SCU backend / DICOMWeb-frontend outbound DIMSE config.
    pub dimse_client: Option<DimseClientConfig>,
    /// Named C-MOVE destinations.  Each entry maps an AE title to the
    /// host/port the gateway connects to when forwarding C-MOVE sub-operations.
    #[serde(default)]
    pub move_destinations: Vec<MoveDestinationConfig>,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub observe: ObserveConfig,
    /// Browser administration and observation UI.
    #[serde(default)]
    pub admin: AdminConfig,
    /// What the admin UI's Performance tab records.
    #[serde(default)]
    pub performance: PerformanceConfig,
    /// Decoding pixel data into viewable images (plan 36).
    #[serde(default)]
    pub render: RenderConfig,
    pub auth: Option<AuthConfig>,
    /// The gateway's own certificate authority, which issues client
    /// certificates on the admin UI's Clients page.
    #[serde(default)]
    pub pki: PkiConfig,
    /// FHIR R4 integration — local server or push to external server.
    /// Only active when `backend.mode = "archive"`.
    pub fhir: Option<FhirConfig>,
    /// IHE ATNA audit trail.
    #[serde(default)]
    pub atna: AtnaConfig,
}

impl Config {
    /// The `[atna.repository]` section when it is switched on.
    pub fn audit_repository(&self) -> Option<&AuditRepositoryConfig> {
        self.atna.repository.as_ref().filter(|r| r.enabled)
    }

    /// The `[atna.audit]` section when it is switched on.
    pub fn audit_sender(&self) -> Option<&AuditSenderConfig> {
        self.atna.audit.as_ref().filter(|a| a.enabled)
    }

    /// The `[archive]` section when the archive browser is to be served: it is
    /// switched on and there is a local archive for it to browse.
    pub fn archive_browser(&self) -> Option<&ArchiveConfig> {
        if self.backend.mode != BackendMode::Archive {
            return None;
        }
        self.archive.as_ref().filter(|a| a.browser)
    }
}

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

// ── Section structs ───────────────────────────────────────────────────────────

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
    /// data. Guards the association slot against peers that connect and go
    /// silent — the slot is held for the association's whole lifetime, so an
    /// idle association is an indefinitely leaked slot. `0` disables the
    /// timeout. Default: 300.
    #[serde(default = "default_scp_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Abstract syntaxes accepted on top of the built-in set — typically
    /// private (vendor) storage SOP Class UIDs.
    #[serde(default)]
    pub extra_sop_classes: Vec<String>,
    /// Accept every abstract syntax a peer proposes, listed or not. Services
    /// the gateway does not implement are then refused at DIMSE level instead
    /// of at negotiation. Default: false.
    #[serde(default)]
    pub accept_unknown_sop_classes: bool,
    /// Compressed transfer syntaxes accepted on top of Explicit and Implicit
    /// VR Little Endian (plan 49). Only RLE Lossless (`1.2.840.10008.1.2.5`)
    /// is allowed for now. The requestor's order decides which syntax a
    /// context gets. Default: every allowed one; `[]` accepts native only.
    #[serde(default = "default_compressed_transfer_syntaxes")]
    pub compressed_transfer_syntaxes: Vec<String>,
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
            extra_sop_classes: Vec::new(),
            accept_unknown_sop_classes: false,
            compressed_transfer_syntaxes: default_compressed_transfer_syntaxes(),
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct DicomWebConfig {
    pub base_url: String,
    /// Explicitly enable TLS for the outbound DICOMWeb backend connection.
    ///
    /// If omitted, TLS is inferred from `base_url` (https://) and TLS material.
    pub use_tls: Option<bool>,
    /// Optional hostname override for TLS verification/SNI.
    pub tls_server_name: Option<String>,
    /// Custom CA certificate (PEM) used to verify HTTPS server cert.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// Fallback bearer token for clients that cannot supply one themselves.
    /// Used only when the client presented no credential; a client-presented
    /// credential is always relayed in preference to this.
    pub auth_token: Option<String>,
    /// Minimum number of instances in a series to trigger parallel WADO-RS retrieval.
    /// When absent (default), the single-request series-level GET is always used.
    #[serde(default)]
    pub parallel_retrieve_threshold: Option<usize>,
    /// Maximum concurrent WADO-RS instance-level connections when parallel retrieval
    /// is active. Ignored when `parallel_retrieve_threshold` is absent.
    #[serde(default = "default_max_parallel_connections")]
    pub max_parallel_connections: usize,
    /// How long a retrieve may wait for a slot in the WADO-RS connection pool
    /// before failing. Without a bound, a caller queued behind long transfers
    /// waits indefinitely with no way to signal back-pressure. `0` waits
    /// forever (the pre-timeout behaviour). Default: 300.
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
    /// Services the gateway does not use toward this server. An operation that
    /// needs one fails instead; where QIDO-RS only speeds something up (the
    /// parallel retrieve, the SOP classes proposed for a C-GET) it is done
    /// without it. SEND-RS is not a backend service.
    #[serde(default)]
    pub disabled_services: Vec<DicomWebService>,
    /// `"binary"` (the default) or `"json"`: see [`BackendEncoding`].
    #[serde(default)]
    pub encoding: BackendEncoding,
    /// `retrieve_cache*`: see [`RetrieveCacheConfig`]. Used only behind the
    /// DICOMweb frontend offering JSON, with `encoding = "binary"`.
    #[serde(flatten)]
    pub cache: RetrieveCacheConfig,
}

fn default_max_parallel_connections() -> usize {
    20
}

impl DicomWebConfig {
    pub fn service_enabled(&self, service: DicomWebService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// Ceiling on the wait for a pool slot, or `None` to wait indefinitely.
    pub fn acquire_timeout(&self) -> Option<std::time::Duration> {
        (self.acquire_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.acquire_timeout_secs))
    }

    pub fn use_tls_enabled(&self) -> bool {
        self.use_tls.unwrap_or_else(|| {
            self.base_url
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("https://")
                || self.tls_server_name.is_some()
                || self.tls_ca_cert.is_some()
                || self.tls_client_cert.is_some()
                || self.tls_client_key.is_some()
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArchiveConfig {
    pub dir: PathBuf,
    #[serde(default = "default_true")]
    pub accept_any_aet: bool,
    #[serde(default)]
    pub allowed_callers: Vec<AllowedCaller>,
    /// Enable the non-standard DICOMWeb DELETE extension (study / series /
    /// instance removal). Only honoured by the local archive backend.
    #[serde(default = "default_true")]
    pub allow_delete: bool,
    /// Allow correcting, merging and moving patients on the admin UI's
    /// Patients page (plan 32). Off, the page only lists them.
    #[serde(default)]
    pub allow_patient_edit: bool,
    /// Enable the non-standard `{mount}/changes` feed — a monotonic change log
    /// a client polls with a cursor instead of re-running QIDO. Only honoured
    /// by the local archive backend.
    #[serde(default = "default_true")]
    pub changes: bool,
    /// How many change-log entries to keep. Older entries are pruned after each
    /// recorder flush; `0` is unbounded. Retention is by count, not age, so the
    /// disk cost is bounded by a number an operator can reason about.
    #[serde(default = "default_changes_retain")]
    pub changes_retain: u64,
    /// Serve the archive browser: a read-only page that searches the archive
    /// over QIDO-RS, on a listener of its own. Off by default.
    ///
    /// No login and no TLS yet — it is a test feature. Anyone who can reach
    /// `browser_bind_addr` can read every patient's studies, which is why the
    /// address is loopback unless changed.
    #[serde(default)]
    pub browser: bool,
    #[serde(default = "default_browser_bind_addr")]
    pub browser_bind_addr: String,
}

impl ArchiveConfig {
    /// The archive browser's parsed listen address, or the parse error.
    pub fn browser_socket_addr(&self) -> Result<std::net::SocketAddr> {
        self.browser_bind_addr
            .trim()
            .parse()
            .map_err(|e| anyhow!("Invalid [archive] browser_bind_addr {:?}: {e}", self.browser_bind_addr))
    }
}

fn default_changes_retain() -> u64 {
    100_000
}

pub fn default_browser_bind_addr() -> String { "127.0.0.1:8090".to_string() }

#[derive(Debug, Clone, Deserialize)]
pub struct AllowedCaller {
    pub ip: Option<String>,
    pub aet: Option<String>,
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

/// Retrieval method used by the DIMSE SCU backend.
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrieveMethod {
    #[default]
    CGet,
    CMove,
}

/// Configuration for the DIMSE SCU (outbound connections to a PACS).
/// Used both as the backend when frontend.mode = "dicom_web",
/// and as the backend when backend.mode = "dimse".
#[derive(Debug, Clone, Deserialize)]
pub struct DimseClientConfig {
    pub host: String,
    pub port: u16,
    pub calling_ae_title: String,
    pub called_ae_title: String,
    #[serde(default = "default_max_associations")]
    pub max_connections: usize,
    /// How long an operation may wait for a slot in the outbound association
    /// pool before failing. A permit is held for a whole C-GET/C-MOVE transfer,
    /// so without a bound a queued caller can wait for minutes with no way to
    /// signal back-pressure. `0` waits forever (the pre-timeout behaviour).
    /// Default: 300.
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
    /// Smallest number of instances in a retrieve scope worth splitting over
    /// several C-GET associations.
    ///
    /// `dicom-ul` negotiates no Asynchronous Operations Window, so one C-GET
    /// association costs a network round trip per instance; several in parallel
    /// are the achievable form of the same win. Reaching the split costs one
    /// C-FIND for the scope's inventory, which is why small retrieves stay on
    /// one association. `0` keeps one association whatever the size — for a
    /// PACS that tolerates only one.
    #[serde(default = "default_parallel_retrieve_threshold")]
    pub parallel_retrieve_threshold: usize,
    /// C-GET associations one split retrieve may use at once. Ignored when
    /// `parallel_retrieve_threshold` is `0`; clamped to at least 1.
    #[serde(default = "default_retrieve_associations")]
    pub retrieve_associations: usize,
    /// Seconds a C-FIND or C-ECHO association stays open after its operation,
    /// for the next one with the same credential to reuse instead of
    /// negotiating a new one. At most two are kept per credential, none is
    /// reused once a minute old, and they count against `max_connections`:
    /// an operation that finds no association free closes an idle one. Kept
    /// below the idle timeouts PACSes commonly use. `0` closes every
    /// association after its operation. Default: 20.
    #[serde(default = "default_idle_association_secs")]
    pub idle_association_secs: u64,
    /// Largest PDU the gateway accepts on an association it opens, in bytes.
    ///
    /// On a C-GET this is what bounds the C-STORE PDUs the PACS sends back, so
    /// a small value costs a round trip per fragment of every instance. The
    /// default matches `frontend.scp.max_pdu_length`, which is what the
    /// gateway advertises as an SCP. Capped by dicom-ul at 4 MiB.
    #[serde(default = "default_max_pdu")]
    pub max_pdu_length: u32,
    /// Explicitly enable TLS for the outbound DIMSE backend connection.
    ///
    /// If omitted, TLS is inferred from TLS-related fields.
    pub use_tls: Option<bool>,
    /// Server name (SNI) for DICOM-TLS. Presence enables TLS on this connection.
    /// Usually the same as `host` unless a DNS name differs from the IP/hostname used to connect.
    pub tls_server_name: Option<String>,
    /// Custom CA certificate (PEM) used to verify the PACS certificate.
    /// When absent, the OS trust store is used.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS. Requires `tls_client_key`.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// Fallback JWT for clients that cannot supply one themselves, sent as a
    /// User Identity sub-item. Used only when the client presented no
    /// credential; a client-presented credential is always relayed instead.
    pub auth_token: Option<String>,
    /// Whether to use C-GET (default) or C-MOVE for retrieval.
    #[serde(default)]
    pub retrieve_method: RetrieveMethod,
    /// AE title under which the local C-MOVE listener identifies itself.
    /// Required when `retrieve_method = "c_move"`.
    /// May use the `RET<port>` convention (e.g. `RET11113`) to encode the listen
    /// port directly in the AET — in that case `move_port` may be omitted.
    pub move_aet: Option<String>,
    /// TCP port on which the local C-MOVE listener binds (`0.0.0.0:<port>`).
    /// Optional when `move_aet` encodes the port via the `RET<port>` convention.
    pub move_port: Option<u16>,
    /// Private (vendor) storage SOP Class UIDs to propose on outbound
    /// associations to the PACS, on top of the built-in set.
    #[serde(default)]
    pub extra_sop_classes: Vec<String>,
    /// Services the gateway does not use toward the PACS. An operation that
    /// needs one fails instead, except a retrieve: with `retrieve_method`
    /// disabled it uses the other of C-GET and C-MOVE.
    #[serde(default)]
    pub disabled_services: Vec<DimseService>,
    /// `retrieve_cache*`: see [`RetrieveCacheConfig`].
    #[serde(flatten)]
    pub cache: RetrieveCacheConfig,
}

/// The WADO-RS retrieve cache of a backend that has no `/metadata` of its own
/// (`retrieve_cache*`, flattened into `[dimse_client]` and `[dicomweb]`).
#[derive(Debug, Clone, Deserialize)]
pub struct RetrieveCacheConfig {
    /// Keep what WADO-RS `/metadata` retrieved, so the bulk data and frame
    /// requests a viewer sends next are served without a second retrieve. The
    /// cache lives in `{instance_dir}/retrieve-cache/`, is wiped at every
    /// start and stop, and serves an entry only to the token that filled it.
    /// Without it `/metadata`, bulk data and frames are not offered through a
    /// DIMSE backend, nor through a DICOMweb backend with `encoding =
    /// "binary"`. Default: true.
    #[serde(default = "default_true")]
    pub retrieve_cache: bool,
    /// Largest total size of the cached files; the least recently used are
    /// evicted beyond it. Default: 4 GiB.
    #[serde(default = "default_retrieve_cache_max_bytes")]
    pub retrieve_cache_max_bytes: u64,
    /// Seconds after its last use a cached instance expires. Default: 600.
    #[serde(default = "default_retrieve_cache_idle_secs")]
    pub retrieve_cache_idle_secs: u64,
    /// Seconds after its retrieve a cached instance expires whatever its use,
    /// bounding how stale it can be relative to the server. Default: 3600.
    #[serde(default = "default_retrieve_cache_max_age_secs")]
    pub retrieve_cache_max_age_secs: u64,
}

impl Default for RetrieveCacheConfig {
    fn default() -> Self {
        Self {
            retrieve_cache: true,
            retrieve_cache_max_bytes: default_retrieve_cache_max_bytes(),
            retrieve_cache_idle_secs: default_retrieve_cache_idle_secs(),
            retrieve_cache_max_age_secs: default_retrieve_cache_max_age_secs(),
        }
    }
}

impl RetrieveCacheConfig {
    /// No cache, for tests that build a backend config by hand.
    pub fn off() -> Self {
        Self { retrieve_cache: false, ..Self::default() }
    }
}

impl DimseClientConfig {
    pub fn service_enabled(&self, service: DimseService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// How a retrieve reaches the PACS: `retrieve_method` while it is enabled,
    /// otherwise the other one, or `None` with both disabled.
    pub fn effective_retrieve_method(&self) -> Option<RetrieveMethod> {
        let service = |m: &RetrieveMethod| match m {
            RetrieveMethod::CGet => DimseService::CGet,
            RetrieveMethod::CMove => DimseService::CMove,
        };
        let other = match self.retrieve_method {
            RetrieveMethod::CGet => RetrieveMethod::CMove,
            RetrieveMethod::CMove => RetrieveMethod::CGet,
        };
        [self.retrieve_method.clone(), other]
            .into_iter()
            .find(|m| self.service_enabled(service(m)))
    }

    /// How a retrieve of `instances` instances is split: the number of C-GET
    /// associations to use, 1 when it is not worth splitting.
    pub fn retrieve_associations_for(&self, instances: usize) -> usize {
        if self.parallel_retrieve_threshold == 0 || instances < self.parallel_retrieve_threshold {
            1
        } else {
            self.retrieve_associations.max(1)
        }
    }

    /// Whether a retrieve takes an inventory C-FIND up front to look for a
    /// split worth making.
    pub fn splits_retrieves(&self) -> bool {
        self.parallel_retrieve_threshold > 0 && self.service_enabled(DimseService::CFind)
    }
    /// Port the local C-MOVE listener binds: `move_port`, or the one a
    /// `RET<port>` AE title encodes. `None` when neither says, which is what
    /// stops the backend being built.
    pub fn move_listener_port(&self) -> Option<u16> {
        self.move_port
            .or_else(|| self.move_aet.as_deref().and_then(aet_implied_port))
    }

    /// Ceiling on the wait for a pool slot, or `None` to wait indefinitely.
    pub fn acquire_timeout(&self) -> Option<std::time::Duration> {
        (self.acquire_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.acquire_timeout_secs))
    }

    pub fn use_tls_enabled(&self) -> bool {
        self.use_tls.unwrap_or_else(|| {
            self.tls_server_name.is_some()
                || self.tls_ca_cert.is_some()
                || self.tls_client_cert.is_some()
                || self.tls_client_key.is_some()
        })
    }
}

/// If an AE title follows the `RET<number>` convention (e.g. `RET1234`),
/// return the embedded number as the implied C-MOVE listener port.
pub fn aet_implied_port(aet: &str) -> Option<u16> {
    aet.trim().strip_prefix("RET")?.parse().ok()
}

// ── Authentication ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ClientAuthConfig {
    pub ae_title: String,
    #[serde(default)]
    pub description: String,
    /// hex(SHA-256(jwt_string)) — the plaintext token is never stored.
    /// Empty for a client that has no token (one adopted on the Clients page).
    #[serde(default)]
    pub token_hash: String,
    /// Serial (hex) of the certificate the gateway CA issued to this client.
    /// What revoking the client adds to the CRL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_serial: Option<String>,
    /// SHA-256 of that certificate, hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_fingerprint: Option<String>,
    /// When that certificate expires, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_not_after: Option<String>,
    /// When the client was onboarded, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthConfig {
    /// 32-byte HMAC-SHA256 signing key, hex-encoded (64 hex chars).
    pub secret_key: String,
    #[serde(default)]
    pub clients: Vec<ClientAuthConfig>,
    /// Tie a token to the identity it was issued for: a DIMSE caller's AE
    /// title, and the common name of any client certificate, must equal the
    /// token's subject. On by default; `false` restores the behaviour before
    /// plan 31, where any registered token was accepted from any caller.
    #[serde(default = "default_true")]
    pub bind_identity: bool,
}

/// Where the gateway keeps its own certificate authority.
///
/// Every key is optional: the default is a folder per instance next to the
/// configuration, `pki/<instance>/`, see [`crate::pki::PkiPaths`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PkiConfig {
    /// CA certificate, PEM.
    pub ca_cert: Option<PathBuf>,
    /// CA private key, PEM. Written 0600 and never overwritten.
    pub ca_key: Option<PathBuf>,
    /// The CRL the CA signs when a client is revoked.
    pub crl: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub file: bool,
    /// Directory the log files are written to.
    ///
    /// A relative path resolves against the directory holding the config file,
    /// **not** the process working directory — a service started by systemd or
    /// the Windows SCM inherits a working directory that has nothing to do with
    /// the deployment folder.  Defaults to `logs` next to the config file.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Keep the in-memory log ring buffer that feeds the TUI and the `attach`
    /// observer.  Populated even when no TUI is rendering, so that a service
    /// can be observed after the fact.
    #[serde(default = "default_true")]
    pub ring_buffer: bool,
    /// Start a new log file once the current one reaches this many bytes.
    ///
    /// Accepts `"10MB"`, `"512KB"` or a plain byte count in TOML; `0` disables
    /// size rolling, which is the old behaviour of one file per process start.
    #[serde(default = "default_max_file_size", deserialize_with = "de_size")]
    pub max_file_size: u64,
    /// Delete this instance's log files once they are older than this many
    /// days.  `0` keeps them forever.
    #[serde(default = "default_retain_days")]
    pub retain_days: u64,
    /// Hard cap on the number of files kept per instance, applied after
    /// `retain_days`.  `0` disables the cap.
    ///
    /// `retain_days` alone does not bound the disk footprint: a debug-level
    /// instance can roll many files a day, all of them inside the age window.
    #[serde(default = "default_max_files")]
    pub max_files: usize,
}

/// Accept either a byte count (`10485760`) or a human-written size (`"10MB"`).
///
/// The suffixes are 1024-based, which is how an operator sizing a log
/// directory reads them.
fn de_size<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<u64, D::Error> {
    use serde::de::Error as _;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Bytes(u64),
        Text(String),
    }

    match Size::deserialize(de)? {
        Size::Bytes(n) => Ok(n),
        Size::Text(s) => parse_size(&s).map_err(D::Error::custom),
    }
}

fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    let digits = t.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c.is_whitespace());
    let unit = t[digits.len()..].trim().to_ascii_uppercase();

    let factor = match unit.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        other => return Err(format!("unknown size unit `{other}` in `{s}`")),
    };

    digits
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("`{s}` is not a size — expected e.g. `10MB` or a byte count"))?
        .checked_mul(factor)
        .ok_or_else(|| format!("`{s}` overflows a byte count"))
}

// Hand-written rather than derived: the derived `Default` would ignore the
// `#[serde(default = "…")]` attributes and yield `level = ""` /
// `ring_buffer = false` whenever the `[log]` section is omitted entirely.
impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            file: false,
            dir: None,
            ring_buffer: true,
            max_file_size: default_max_file_size(),
            retain_days: default_retain_days(),
            max_files: default_max_files(),
        }
    }
}

/// Observability endpoint — the local socket / named pipe that `dicom-gateway
/// attach` and the tray application read live state from.
#[derive(Debug, Clone, Deserialize)]
pub struct ObserveConfig {
    /// Expose the endpoint at all.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Allow state-changing commands (currently: deleting FHIR subscriptions).
    /// Read-only by default — the endpoint carries transfer metadata and is not
    /// a debug port.
    #[serde(default)]
    pub allow_control: bool,
    /// Override the socket path / pipe name.  Defaults to
    /// `<config dir>/.dicom-gateway-<stem>.sock` on unix and
    /// `\\.\pipe\dicom-gateway-<stem>` on Windows.
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// Principal admitted to the endpoint besides the account the instance runs
    /// as — needed when a system-scope service runs under a different account
    /// than the operator observing it.
    ///
    /// Unix: a group name, granted read access to the socket (mode 0640 instead
    /// of 0600).
    ///
    /// Windows: an account or group (`DOMAIN\user`, `.\Operators`, `Remote
    /// Desktop Users`) or a literal SID, added to the named pipe's DACL with
    /// read/write access to the byte stream and nothing more.  Defaults to the
    /// owner of this configuration file, since the SCM runs every service as
    /// LocalSystem and the operator's tray never elevates.
    #[serde(default)]
    pub group: Option<String>,
}

impl Default for ObserveConfig {
    fn default() -> Self {
        Self { enabled: true, allow_control: false, socket: None, group: None }
    }
}

// ── Admin UI ──────────────────────────────────────────────────────────────────

/// One operator account for the browser administration UI.
///
/// Separate from `[auth]`: those are AE-title-scoped JWT clients that read and
/// write *data*, these are people who administer the gateway. Conflating them
/// would let a vendor's transfer credential reconfigure the instance.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminUserConfig {
    pub name: String,
    /// argon2id PHC string, written by the password tooling — never a plaintext
    /// password. An account whose hash is empty can never authenticate.
    #[serde(default)]
    pub password_hash: String,
    /// May read the audit repository (plan 44). Off by default: the audit
    /// log names patients and who looked at them.
    #[serde(default)]
    pub audit_reader: bool,
}

/// Browser administration and observation UI, served by the instance itself.
///
/// Each instance serves its own UI on its own port, so several gateways sharing
/// a deployment folder stay independently observable.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminConfig {
    /// Serve the UI at all. Off by default: an instance nobody asked to
    /// administer from a browser opens no extra port.
    #[serde(default)]
    pub enabled: bool,
    /// Address to serve on. Loopback by default — reaching the UI across the
    /// network is an explicit decision, and one that carries requirements (see
    /// [`AdminConfig::listen_refusal`]).
    #[serde(default = "default_admin_bind_addr")]
    pub bind_addr: String,
    /// TLS certificate for the admin listener. Deliberately independent of the
    /// `[frontend]` material — see [`AdminConfig::tls_material`].
    pub tls_cert: Option<PathBuf>,
    /// Private key matching `tls_cert`.
    pub tls_key: Option<PathBuf>,
    /// TLS protocol versions for the admin listener. Defaults to TLS 1.3 only.
    #[serde(default)]
    pub tls_version_mode: FrontendTlsVersionMode,
    /// Demand a client certificate on top of the session login, verified
    /// against `tls_client_ca`.
    #[serde(default)]
    pub require_client_cert: bool,
    /// CA bundle the admin UI verifies operator certificates against.
    ///
    /// Separate from `[frontend] tls_client_ca`, which also trusts the gateway
    /// CA once clients are onboarded: a certificate issued to a modality must
    /// not open the admin UI. Unset, the frontend's CA is used — but never when
    /// that is the gateway CA or the bundle that contains it.
    pub tls_client_ca: Option<PathBuf>,
    /// How long a login stays valid.
    #[serde(default = "default_session_ttl_minutes")]
    pub session_ttl_minutes: u64,
    /// Permit the UI to write the configuration file.
    #[serde(default = "default_true")]
    pub allow_config_write: bool,
    /// Permit the UI to ask the service to restart itself.
    #[serde(default = "default_true")]
    pub allow_restart: bool,
    /// Serve `/api/backend/auth-token`, which replaces the relaying backend's
    /// fallback `auth_token` at runtime, without a restart (plan 40). The
    /// endpoint takes no session and no CSRF header, so a rotator script can
    /// call it; it relies on the listener's binding, TLS and client
    /// certificate alone. Off by default.
    #[serde(default)]
    pub allow_token_api: bool,
    /// Waive the account requirement for a non-loopback `bind_addr`, so the
    /// UI can be served across the network without a login. Meant for closed
    /// test networks; TLS is still required. Configured accounts still demand
    /// a login — this only permits running without any.
    #[serde(default)]
    pub allow_network_without_login: bool,
    /// Waive the TLS requirement for a non-loopback `bind_addr`, so the UI can
    /// be served across the network over plain HTTP. Meant for closed test
    /// networks. A login, if accounts are configured, then travels in clear.
    #[serde(default)]
    pub allow_network_without_tls: bool,
    #[serde(default)]
    pub users: Vec<AdminUserConfig>,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_admin_bind_addr(),
            tls_cert: None,
            tls_key: None,
            tls_version_mode: FrontendTlsVersionMode::default(),
            require_client_cert: false,
            tls_client_ca: None,
            session_ttl_minutes: default_session_ttl_minutes(),
            allow_config_write: true,
            allow_restart: true,
            allow_token_api: false,
            allow_network_without_login: false,
            allow_network_without_tls: false,
            users: Vec::new(),
        }
    }
}

impl AdminConfig {
    /// Parsed listen address, or the parse error.
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr> {
        self.bind_addr
            .parse()
            .map_err(|e| anyhow!("Invalid [admin] bind_addr {:?}: {e}", self.bind_addr))
    }

    /// Certificate and key for the admin listener, or `None` for plain HTTP.
    ///
    /// Deliberately does **not** fall back to the `[frontend]` certificate.
    /// Inheriting it would mean that merely enabling the UI on a TLS-configured
    /// instance silently produced an HTTPS listener, leaving the operator to
    /// guess the scheme — and guessing wrong answers a browser with a TLS alert
    /// rendered as line noise. The scheme is now a direct consequence of
    /// whether these two keys are set.
    pub fn tls_material(&self) -> Option<(&Path, &Path)> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => Some((cert.as_path(), key.as_path())),
            _ => None,
        }
    }

    /// URL scheme this listener answers on.
    pub fn scheme(&self) -> &'static str {
        if self.tls_material().is_some() { "https" } else { "http" }
    }

    /// URL to point a browser at, or `None` when the UI is switched off.
    ///
    /// A wildcard bind is an address to *listen* on, not one to *connect* to:
    /// `http://0.0.0.0:8443` is refused outright by some browsers and resolved
    /// unpredictably by others. Loopback is the one address a wildcard listener
    /// is always reachable on from the machine running it, which is where the
    /// tray offering this link also runs.
    pub fn browse_url(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let addr = self.socket_addr().ok()?;
        let host = match addr.ip() {
            std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
            std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
            std::net::IpAddr::V4(ip) => ip.to_string(),
            // A literal IPv6 host in a URL has to be bracketed.
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        };
        Some(format!("{}://{host}:{}/", self.scheme(), addr.port()))
    }

    /// Why this listener must not be started, or `None` when it may be.
    ///
    /// Everything admin-related refuses the *listener*, never the gateway: a
    /// typo in a UI setting must not take DICOM service off the air. The caller
    /// logs the reason at ERROR and carries on serving.
    ///
    /// The payload behind this port is the same transfer metadata the observe
    /// endpoint restricts to the owning user — study, series and SOP instance
    /// UIDs, peer AE titles — so exposing it beyond loopback is gated on TLS
    /// and on there being an account to authenticate against.
    pub fn listen_refusal(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }

        let addr = match self.socket_addr() {
            Ok(addr) => addr,
            Err(e) => return Some(e.to_string()),
        };

        if addr.ip().is_loopback() {
            return None;
        }

        if !self.allow_network_without_tls && self.tls_material().is_none() {
            return Some(format!(
                "[admin] bind_addr {addr} is not loopback, which requires TLS: set \
                 admin.tls_cert and admin.tls_key \
                 (or admin.allow_network_without_tls = true on a closed test network)"
            ));
        }

        if !self.allow_network_without_login
            && self.users.iter().all(|u| u.password_hash.trim().is_empty())
        {
            return Some(format!(
                "[admin] bind_addr {addr} is not loopback, which requires at least one \
                 [[admin.users]] entry carrying a password_hash \
                 (or admin.allow_network_without_login = true on a closed test network)"
            ));
        }

        None
    }
}

// ── Performance measurement ───────────────────────────────────────────────────

/// One kind of operation the admin UI's Performance tab can record.
#[derive(Debug)]
pub struct PerfOperation {
    /// Identifier used in `[performance] exclude` and on the wire.
    pub id: &'static str,
    pub label: &'static str,
}

/// Every recordable operation kind, in the order the Performance tab lists them.
///
/// Plain data beside the configuration that names it, apart from the gateway's
/// own `OpKind`, so the config editor's form can list it without the
/// measurement code. A test in the gateway pins the two to each other.
pub const PERF_OPERATIONS: &[PerfOperation] = &[
    PerfOperation { id: "c_echo", label: "C-ECHO" },
    PerfOperation { id: "c_find", label: "C-FIND" },
    PerfOperation { id: "c_get", label: "C-GET" },
    PerfOperation { id: "c_move", label: "C-MOVE" },
    PerfOperation { id: "c_store", label: "C-STORE" },
    PerfOperation { id: "qido_studies", label: "QIDO-RS studies" },
    PerfOperation { id: "qido_series", label: "QIDO-RS series" },
    PerfOperation { id: "qido_instances", label: "QIDO-RS instances" },
    PerfOperation { id: "wado_study", label: "WADO-RS study" },
    PerfOperation { id: "wado_series", label: "WADO-RS series" },
    PerfOperation { id: "wado_instance", label: "WADO-RS instance" },
    PerfOperation { id: "wado_metadata", label: "WADO-RS metadata" },
    PerfOperation { id: "wado_bulkdata", label: "WADO-RS bulk data" },
    PerfOperation { id: "wado_frames", label: "WADO-RS frames" },
    PerfOperation { id: "stow", label: "STOW-RS" },
    PerfOperation { id: "delete", label: "DELETE" },
    PerfOperation { id: "send_rs", label: "SEND-RS" },
    PerfOperation { id: "changes", label: "Changes feed" },
    PerfOperation { id: "fhir", label: "FHIR" },
];

/// What the admin UI's Performance tab records.
#[derive(Debug, Clone, Deserialize)]
pub struct PerformanceConfig {
    /// Operation kinds not recorded at all, by [`PerfOperation::id`]. The tab
    /// can switch one back on until the next restart.
    ///
    /// Defaults to the change feed: clients poll it continuously, and every
    /// poll would otherwise be a near-identical row crowding out the rest.
    /// An id that names no operation is logged and ignored, never fatal.
    #[serde(default = "default_perf_exclude")]
    pub exclude: Vec<String>,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self { exclude: default_perf_exclude() }
    }
}

/// Rendering pixel data to JPEG/PNG for viewing: the archive browser's
/// `/rendered` today, the DICOMweb frontend's later.
///
/// Its own section rather than part of a listener's: the switch and the limit
/// belong to the renderer, wherever it is served.
#[derive(Debug, Clone, Deserialize)]
pub struct RenderConfig {
    /// Off: nothing is decoded, and the rendered resources answer 404.
    /// Decoding is the most CPU- and memory-hungry request the gateway
    /// answers, which an exposed instance may not want to offer.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Largest decoded frame rendered, in bytes; a bigger one is refused
    /// before anything is read or decoded.
    #[serde(default = "default_render_max_decoded_bytes")]
    pub max_decoded_bytes: u64,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self { enabled: true, max_decoded_bytes: default_render_max_decoded_bytes() }
    }
}

// ── Defaults ──────────────────────────────────────────────────────────────────

fn default_perf_exclude() -> Vec<String> { vec!["changes".to_string()] }
fn default_render_max_decoded_bytes() -> u64 { 256 << 20 }
fn default_retrieve_cache_max_bytes() -> u64 { 4 << 30 }
fn default_retrieve_cache_idle_secs() -> u64 { 600 }
fn default_retrieve_cache_max_age_secs() -> u64 { 3600 }
fn default_ae_title() -> String { "DICOM-GATEWAY".to_string() }
fn default_host() -> String { "0.0.0.0".to_string() }
fn default_port() -> u16 { 11112 }
fn default_max_pdu() -> u32 { 262_144 }
fn default_parallel_retrieve_threshold() -> usize { 50 }
fn default_retrieve_associations() -> usize { 4 }
fn default_idle_association_secs() -> u64 { 20 }
fn default_max_associations() -> usize { 10 }
fn default_cmove_associations() -> usize { 5 }
fn default_scp_idle_timeout_secs() -> u64 { 300 }
fn default_acquire_timeout_secs() -> u64 { 300 }
fn default_log_level() -> String { "info".to_string() }
fn default_max_file_size() -> u64 { 10 * 1024 * 1024 }
fn default_retain_days() -> u64 { 30 }
// 100 files of 10 MB bound an instance at ~1 GB, while leaving ample room for
// the restart-a-day deployment that fills the 30-day window with 30 files.
fn default_max_files() -> usize { 100 }
fn default_true() -> bool { true }
fn default_bind_addr() -> String { "0.0.0.0:8080".to_string() }
fn default_dicomweb_path() -> String { "/dicomweb".to_string() }
fn default_admin_bind_addr() -> String { "127.0.0.1:8443".to_string() }
fn default_session_ttl_minutes() -> u64 { 60 }

// ── Load & validate ───────────────────────────────────────────────────────────

// ── Instance path resolution ──────────────────────────────────────────────────

/// Directory that an instance's relative paths resolve against: the directory
/// holding its config file.
///
/// Everything an instance owns — its log directory, its archive — lives next to
/// its config, so a service can be installed to run in place without inheriting
/// the process working directory (`/` under systemd, `C:\Windows\System32`
/// under the Windows SCM).
pub fn base_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The file stem of a config path — the instance name used for log file names,
/// service names and socket names.
pub fn instance_name(config_path: &Path) -> String {
    config_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dicom-gateway".to_string())
}

impl Config {
    /// The configured `name`, trimmed; `None` when absent or blank.
    pub fn display_name(&self) -> Option<String> {
        self.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
    }
}

/// The file name of a config path, as the web pages show it next to `name`.
pub fn config_file_name(config_path: &Path) -> String {
    config_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string())
}

/// Rewrite every instance-owned relative path so it is anchored at the config
/// file's directory instead of the process working directory.
///
/// For the usual interactive invocation (`dicom-gateway --config x.toml run`
/// from the folder holding `x.toml`) the results are identical to treating them
/// as CWD-relative; the behaviour only differs where it was previously broken.
pub fn resolve_paths(config: &mut Config, config_path: &Path) {
    let base = base_dir(config_path);

    let log_dir = config.log.dir.clone().unwrap_or_else(|| PathBuf::from("logs"));
    config.log.dir = Some(resolve_against(&base, &log_dir));

    if let Some(archive) = config.archive.as_mut() {
        archive.dir = resolve_against(&base, &archive.dir.clone());
    }

    // The admin certificate is instance-owned like the log directory, so it is
    // anchored at the config rather than at the working directory.
    if let Some(cert) = config.admin.tls_cert.clone() {
        config.admin.tls_cert = Some(resolve_against(&base, &cert));
    }
    if let Some(key) = config.admin.tls_key.clone() {
        config.admin.tls_key = Some(resolve_against(&base, &key));
    }
    if let Some(ca) = config.admin.tls_client_ca.clone() {
        config.admin.tls_client_ca = Some(resolve_against(&base, &ca));
    }

    // And every other certificate and key, for the same reason and to the same
    // rule: a path in the file is relative to the file. Left to the working
    // directory they would resolve differently for the service (whose unit sets
    // it to the config directory) than for the same instance started by hand,
    // which is a difference nobody can see in the file.
    let anchor = |path: &mut Option<PathBuf>| {
        if let Some(p) = path.clone() {
            *path = Some(resolve_against(&base, &p));
        }
    };
    for pipeline in config.frontend.scp.pipelines.iter_mut() {
        pipeline.script = resolve_against(&base, &pipeline.script.clone());
        anchor(&mut pipeline.files);
    }
    anchor(&mut config.frontend.tls_cert);
    anchor(&mut config.frontend.tls_key);
    anchor(&mut config.frontend.tls_client_ca);
    anchor(&mut config.frontend.tls_crl);
    anchor(&mut config.pki.ca_cert);
    anchor(&mut config.pki.ca_key);
    anchor(&mut config.pki.crl);
    if let Some(dicomweb) = config.dicomweb.as_mut() {
        anchor(&mut dicomweb.tls_ca_cert);
        anchor(&mut dicomweb.tls_client_cert);
        anchor(&mut dicomweb.tls_client_key);
    }
    if let Some(dimse) = config.dimse_client.as_mut() {
        anchor(&mut dimse.tls_ca_cert);
        anchor(&mut dimse.tls_client_cert);
        anchor(&mut dimse.tls_client_key);
    }
    for dest in config.move_destinations.iter_mut() {
        anchor(&mut dest.tls_ca_cert);
        anchor(&mut dest.tls_client_cert);
        anchor(&mut dest.tls_client_key);
    }
    if let Some(fhir) = config.fhir.as_mut() {
        anchor(&mut fhir.tls_ca_cert);
        anchor(&mut fhir.tls_client_cert);
        anchor(&mut fhir.tls_client_key);
        if let Some(oauth) = fhir.oauth.as_mut() {
            anchor(&mut oauth.tls_ca_cert);
        }
    }
    if let Some(repo) = config.atna.repository.as_mut() {
        let db = repo
            .db
            .clone()
            .unwrap_or_else(|| PathBuf::from("audit").join(format!("{}.db", instance_name(config_path))));
        repo.db = Some(resolve_against(&base, &db));
    }
    if let Some(sender) = config.atna.audit.as_mut() {
        anchor(&mut sender.tls_ca_cert);
        anchor(&mut sender.tls_client_cert);
        anchor(&mut sender.tls_client_key);
        let spool = sender
            .spool_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("audit").join(format!("{}-spool", instance_name(config_path))));
        sender.spool_dir = Some(resolve_against(&base, &spool));
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let config = parse_file(path)?;
    validate(&config)?;
    Ok(config)
}

/// Read and parse `path` without asking whether the result is startable.
///
/// Split out of [`load`] for the two callers that must not be stopped by a
/// refusal: the gateway, which brings logging up first so [`validate`]'s
/// complaint reaches the log file rather than a stderr nobody reads, and the
/// editors, which have to open exactly the unstartable file an operator came
/// to repair.
pub fn parse_file(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("Cannot read config file {}: {}", path.display(), e))?;
    let mut config: Config = toml::from_str(&text)
        .map_err(|e| anyhow!("Cannot parse config file {}: {}", path.display(), e))?;
    resolve_paths(&mut config, path);
    Ok(config)
}

/// Whether `uid` is syntactically a DICOM UID: at most 64 characters of
/// dot-separated numeric components, none empty.
fn is_valid_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 64
        && uid.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// What a PEM file has to hold for the loader that will read it.
enum Pem {
    Certificates,
    PrivateKey,
    Crls,
}

/// Read a certificate or key the way the startup loader will.
///
/// The listeners read this material while coming up and refuse to start
/// without it, so the same reading done here turns "the service did not come
/// back" into a message naming the file, at the moment the path is typed.
fn check_pem(path: &Path, kind: Pem, key: &str) -> Result<()> {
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

/// One socket an instance will open, as a complaint would name it.
/// One socket a configuration opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    /// The key that sets it, for messages: `"[frontend.scp]"`.
    pub what: &'static str,
    pub host: String,
    pub port: u16,
}

impl Listener {
    /// Whether these two would fight over one socket.
    ///
    /// A wildcard host covers every address on its port, so it collides with
    /// anything there; two named hosts only collide when they are the same
    /// one. Hostnames are compared as text — resolving them would make saving
    /// a configuration depend on DNS, and a name that resolves here need not
    /// be the name that resolves on the gateway.
    pub fn collides_with(&self, other: &Listener) -> bool {
        // Port 0 is "give me any free one", which never collides. The C-MOVE
        // listener's tests rely on it.
        self.port != 0
            && self.port == other.port
            && (is_wildcard_host(&self.host)
                || is_wildcard_host(&other.host)
                || self.host.eq_ignore_ascii_case(&other.host))
    }
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(host.trim(), "" | "0.0.0.0" | "::" | "[::]" | "*")
}

/// The sockets this configuration will open, in the order they are explained.
///
/// Only the ones whose failure to bind is fatal, plus the admin UI: it starts
/// before the frontends and so takes the port from under them, which turns a
/// mistyped admin port into an instance that does not come up at all.
///
/// Public because the tray compares these across every configuration in a
/// folder: [`validate`] can only see one file, and two files claiming one port
/// is the same failure seen from outside.
pub fn claimed_listeners(config: &Config) -> Vec<Listener> {
    let mut listeners = Vec::new();

    if config.frontend.mode != FrontendMode::DicomWeb {
        listeners.push(Listener {
            what: "[frontend.scp]",
            host: config.frontend.scp.host.trim().to_string(),
            port: config.frontend.scp.port,
        });
    }

    if config.frontend.mode != FrontendMode::Dimse
        && let Some(addr) = config.frontend.dicomweb.as_ref().and_then(|d| d.socket_addr().ok())
    {
        listeners.push(Listener {
            what: "[frontend.dicomweb] bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    // A malformed or refused admin address is not the gateway's problem — the
    // UI simply does not start — so it only joins the list when it will bind.
    if config.admin.enabled
        && config.admin.listen_refusal().is_none()
        && let Ok(addr) = config.admin.socket_addr()
    {
        listeners.push(Listener {
            what: "[admin] bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    if let Some(addr) = config.archive_browser().and_then(|a| a.browser_socket_addr().ok()) {
        listeners.push(Listener {
            what: "[archive] browser_bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    if let Some(dimse) = config.dimse_client.as_ref()
        && dimse.effective_retrieve_method() == Some(RetrieveMethod::CMove)
        && let Some(port) = dimse.move_listener_port()
    {
        listeners.push(Listener {
            // Bound on every interface, whatever the PACS is reached through.
            what: "[dimse_client] move_port",
            host: "0.0.0.0".to_string(),
            port,
        });
    }

    listeners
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

/// The ITI-20 receiver of `[atna.repository]` (plan 44 part B): parseable
/// addresses and networks, the frontend's certificate and client CA for TLS,
/// and no forwarding back into itself.
fn validate_audit_receiver(config: &Config, repo: &AuditRepositoryConfig) -> Result<()> {
    let tls = repo.listen_tls_addr()?;
    let udp = repo.listen_udp_addr()?;
    repo.networks()?;
    if tls.is_some() {
        let fe = &config.frontend;
        if fe.tls_cert.is_none() || fe.tls_key.is_none() {
            return Err(anyhow!(
                "[atna.repository] listen_tls needs the gateway's certificate: set [frontend] tls_cert and tls_key"
            ));
        }
        if fe.tls_client_ca.is_none() {
            return Err(anyhow!(
                "[atna.repository] listen_tls authenticates its senders by certificate (ITI-19): set [frontend] tls_client_ca"
            ));
        }
    }
    if let Some(sender) = config.audit_sender() {
        let listener = match sender.transport {
            AuditTransport::Tls => tls,
            AuditTransport::Udp => udp,
        };
        if let Some(listener) = listener
            && listener.port() == sender.port()
            && is_this_host(sender.host.trim(), listener.ip())
        {
            return Err(anyhow!(
                "[atna.audit] host {}:{} is this instance's own [atna.repository] listener: records would be \
                 forwarded to themselves",
                sender.host.trim(),
                sender.port()
            ));
        }
    }
    Ok(())
}

/// Whether `host` names the machine a listener bound to `bind` runs on, as
/// far as that can be told without DNS: a loopback name or address, or the
/// bind address itself.
fn is_this_host(host: &str, bind: IpAddr) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified() || ip == bind)
}

/// Every connection that `[atna] enforce = true` refuses, each naming the
/// key to change (plan 43 step 5). Empty when the configuration meets
/// ITI-19: every listener requires a client certificate, every outbound
/// connection is TLS with a client certificate of its own.
///
/// One path is decided at runtime instead: the C-MOVE auto-route
/// `RET<port>`, which the C-MOVE handler refuses under `enforce`.
pub fn atna_refusals(config: &Config) -> Vec<String> {
    let mut refusals = Vec::new();
    let mut refuse = |text: String| refusals.push(text);
    let https = |url: &str| url.trim_start().to_ascii_lowercase().starts_with("https://");
    let fe = &config.frontend;

    // Listeners.
    let dimse = matches!(fe.mode, FrontendMode::Dimse | FrontendMode::Both);
    let dicomweb = matches!(fe.mode, FrontendMode::DicomWeb | FrontendMode::Both);
    if dimse && !fe.dimse_tls_enabled() {
        refuse("the DIMSE listener has no TLS: set [frontend] tls_dimse_enabled = true with tls_cert and tls_key".into());
    }
    if dimse && fe.tls_client_auth_dimse != FrontendClientAuthMode::Required {
        refuse("the DIMSE listener accepts callers without a certificate: set [frontend] tls_client_auth_dimse = \"required\"".into());
    }
    if dicomweb && !fe.dicomweb_tls_enabled() {
        refuse("the DICOMweb listener has no TLS: set [frontend] tls_dicomweb_enabled = true with tls_cert and tls_key".into());
    }
    if dicomweb && fe.tls_client_auth_dicomweb != FrontendClientAuthMode::Required {
        refuse("the DICOMweb listener accepts clients without a certificate: set [frontend] tls_client_auth_dicomweb = \"required\"".into());
    }
    if config.admin.enabled && config.admin.socket_addr().is_ok_and(|a| !a.ip().is_loopback()) {
        if config.admin.tls_material().is_none() {
            refuse("[admin] bind_addr is not loopback and has no TLS: set [admin] tls_cert and tls_key".into());
        }
        if !config.admin.require_client_cert {
            refuse("[admin] bind_addr is not loopback: set [admin] require_client_cert = true".into());
        }
    }
    if let Some(archive) = config.archive_browser()
        && archive.browser_socket_addr().is_ok_and(|a| !a.ip().is_loopback())
    {
        refuse("the archive browser has neither TLS nor a login: set [archive] browser_bind_addr to a loopback address".into());
    }

    // Outbound connections.
    if config.backend.mode == BackendMode::DicomWeb
        && let Some(dw) = &config.dicomweb
    {
        if !dw.use_tls_enabled() || !https(&dw.base_url) {
            refuse("[dicomweb] base_url is not https".into());
        }
        if dw.tls_client_cert.is_none() {
            refuse("[dicomweb] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
    }
    if config.backend.mode == BackendMode::Dimse
        && let Some(dc) = &config.dimse_client
    {
        if !dc.use_tls_enabled() {
            refuse("[dimse_client] has no TLS: set use_tls = true".into());
        }
        if dc.tls_client_cert.is_none() {
            refuse("[dimse_client] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
    }
    for dest in &config.move_destinations {
        let name = dest.ae_title.trim();
        if dest.host.is_some() && dest.tls_server_name.is_none() {
            refuse(format!("[[move_destinations]] {name} has no TLS: set tls_server_name"));
        }
        if dest.send_rs_url.as_deref().is_some_and(|u| !https(u)) {
            refuse(format!("[[move_destinations]] {name} send_rs_url is not https"));
        }
        if dest.tls_client_cert.is_none() {
            refuse(format!("[[move_destinations]] {name} has no client certificate: set tls_client_cert and tls_client_key"));
        }
    }
    if let Some(fhir) = &config.fhir
        && fhir.mode == FhirMode::Remote
    {
        if !https(fhir.endpoint.as_deref().unwrap_or("")) {
            refuse("[fhir] endpoint is not https".into());
        }
        if fhir.tls_client_cert.is_none() {
            refuse("[fhir] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
        if fhir.oauth.as_ref().is_some_and(|o| !https(&o.token_endpoint)) {
            refuse("[fhir.oauth] token_endpoint is not https".into());
        }
    }
    if config.audit_repository().is_some_and(|r| r.listen_udp.is_some()) {
        refuse("[atna.repository] listen_udp receives audit messages neither encrypted nor authenticated: remove it, and use listen_tls".into());
    }
    if let Some(sender) = config.audit_sender() {
        match sender.transport {
            AuditTransport::Udp => {
                refuse("[atna.audit] transport = \"udp\" is neither encrypted nor authenticated: use \"tls\"".into())
            }
            AuditTransport::Tls => {
                if sender.tls_ca_cert.is_none() {
                    refuse("[atna.audit] has no tls_ca_cert to authenticate the Audit Record Repository".into());
                }
                if sender.tls_client_cert.is_none() && fe.tls_cert.is_none() {
                    refuse("[atna.audit] has no client certificate: set tls_client_cert and tls_client_key, or [frontend] tls_cert".into());
                }
            }
        }
    }
    refusals
}

/// What `[frontend.scp] compressed_transfer_syntaxes` may list: the syntaxes
/// the gateway can decode to native for a destination that needs it, and
/// encode for a C-GET requester that asks for them (plan 49). Also the
/// default: each syntax added here is accepted unless an instance says not.
pub const ALLOWED_COMPRESSED_TRANSFER_SYNTAXES: &[&str] = &["1.2.840.10008.1.2.5"];

pub fn default_compressed_transfer_syntaxes() -> Vec<String> {
    ALLOWED_COMPRESSED_TRANSFER_SYNTAXES.iter().map(|s| s.to_string()).collect()
}

pub fn validate(config: &Config) -> Result<()> {
    let extra_lists = std::iter::once(("frontend.scp", &config.frontend.scp.extra_sop_classes))
        .chain(config.dimse_client.as_ref().map(|dc| ("dimse_client", &dc.extra_sop_classes)));
    for (section, uids) in extra_lists {
        if let Some(bad) = uids.iter().find(|uid| !is_valid_uid(uid.trim())) {
            return Err(anyhow!("[{section}] extra_sop_classes: {bad:?} is not a valid UID"));
        }
    }
    for uid in &config.frontend.scp.compressed_transfer_syntaxes {
        let uid = uid.trim();
        if !is_valid_uid(uid) {
            return Err(anyhow!("[frontend.scp] compressed_transfer_syntaxes: {uid:?} is not a valid UID"));
        }
        if !ALLOWED_COMPRESSED_TRANSFER_SYNTAXES.contains(&uid) {
            return Err(anyhow!(
                "[frontend.scp] compressed_transfer_syntaxes: {uid:?} is not supported; only RLE Lossless \
                 (1.2.840.10008.1.2.5) is. Other compressed syntaxes need decoding and encoding the gateway \
                 does not have yet (plan 24)"
            ));
        }
    }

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
    validate_pipelines(config)?;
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
    if config.dicomweb.as_ref().is_some_and(|dw| !dw.service_enabled(DicomWebService::SendRs)) {
        return Err(anyhow!(
            "[dicomweb] disabled_services: \"send_rs\" is a frontend service; \
             disable it under [frontend.dicomweb]"
        ));
    }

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

    // ── Listeners ─────────────────────────────────────────────────────────
    //
    // Everything below is checked here rather than only where the socket is
    // opened. All of it already stops the gateway starting; finding out at
    // that point is finding out with the old listener already down and the
    // editor that wrote the value long gone.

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

    // ── Material read on the way up ───────────────────────────────────────
    //
    // A certificate that cannot be read stops the listener that reads it, and
    // with it the gateway. Material that is merely *absent* does not: the
    // listener says so and serves plaintext, which is why only configured
    // paths are checked here.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> Config {
        toml::from_str(toml).expect("TOML parse failed")
    }

    // ── Pipelines (plan 33) ──────────────────────────────────────────────────

    /// Validate `entries` with `{dir}` standing for a folder that holds
    /// `hooks.rhai`; "" when valid.
    fn pipeline_error(entries: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hooks.rhai"), "fn on_stored(ctx, ds) {}").unwrap();
        let text = entries.replace("{dir}", &dir.path().display().to_string().replace('\\', "/"));
        match validate(&parse(&format!("[frontend]
mode = \"dimse\"
[archive]
dir = \"archive\"
{text}"))) {
            Ok(()) => String::new(),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_pipeline_parses_with_its_params() {
        let cfg = parse(
            r#"
            [[frontend.scp.pipelines]]
            ae_title = "ADD-ATTRS"
            script = "hooks.rhai"
            [frontend.scp.pipelines.params]
            suffix = " [GW]"
            limit = 3
            "#,
        );
        let p = &cfg.frontend.scp.pipelines[0];
        assert_eq!(p.script, PathBuf::from("hooks.rhai"));
        assert!(p.files.is_none());
        assert_eq!(p.params.get("suffix").and_then(|v| v.as_str()), Some(" [GW]"));
        assert_eq!(p.params.get("limit").and_then(|v| v.as_integer()), Some(3));
        assert!(ScpConfig::default().pipelines.is_empty());
    }

    #[test]
    fn a_valid_pipeline_set_is_accepted() {
        let err = pipeline_error(
            r#"
            [[frontend.scp.pipelines]]
            ae_title = "ONE"
            script = "{dir}/hooks.rhai"
            files = "{dir}"
            [[frontend.scp.pipelines]]
            ae_title = "TWO"
            script = "{dir}/hooks.rhai"
            "#,
        );
        assert_eq!(err, "");
    }

    #[test]
    fn impossible_pipelines_are_refused() {
        for (entries, expected) in [
            ("ae_title = \"DICOM-GATEWAY\"
script = \"{dir}/hooks.rhai\"", "must differ"),
            ("ae_title = \"WAY-TOO-LONG-AE-TITLE\"
script = \"{dir}/hooks.rhai\"", "1 to 16"),
            ("ae_title = \"P\"
script = \"{dir}/missing.rhai\"", "is not a file"),
            ("ae_title = \"P\"
script = \"{dir}/hooks.rhai\"
files = \"{dir}/missing\"", "not a folder"),
        ] {
            let err = pipeline_error(&format!("[[frontend.scp.pipelines]]
{entries}"));
            assert!(err.contains(expected), "{entries}: {err}");
        }
        let twice = "[[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"{dir}/hooks.rhai\"
";
        assert!(pipeline_error(&twice.repeat(2)).contains("more than one"));
        let err = validate(&parse(
            "[frontend]
mode = \"dicom_web\"
[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
             [[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"hooks.rhai\"",
        ))
        .unwrap_err()
        .to_string();
        assert!(err.contains("needs the DIMSE SCP"), "{err}");
    }

    #[test]
    fn pipeline_paths_are_relative_to_the_config_file() {
        let mut cfg = parse(
            "[[frontend.scp.pipelines]]
ae_title = \"P\"
script = \"pipelines/a.rhai\"
files = \"pipelines/files\"",
        );
        resolve_paths(&mut cfg, Path::new("/srv/gw/config.toml"));
        let p = &cfg.frontend.scp.pipelines[0];
        assert_eq!(p.script, Path::new("/srv/gw").join("pipelines/a.rhai"));
        assert_eq!(p.files.as_deref(), Some(Path::new("/srv/gw").join("pipelines/files").as_path()));
    }

    // ── Service switches ──────────────────────────────────────────────────────

    #[test]
    fn every_service_is_on_unless_disabled() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            disabled_services = ["c_get", "c_store"]
            [frontend.dicomweb]
            disabled_services = ["send_rs"]
            "#,
        );
        let scp = &cfg.frontend.scp;
        assert!(!scp.service_enabled(DimseService::CGet));
        assert!(!scp.service_enabled(DimseService::CStore));
        assert!(scp.service_enabled(DimseService::CFind));
        let dw = cfg.frontend.dicomweb.as_ref().unwrap();
        assert!(!dw.service_enabled(DicomWebService::SendRs));
        assert!(dw.service_enabled(DicomWebService::Stow));
    }

    /// A typo must not leave the service it meant to switch off running.
    #[test]
    fn an_unknown_service_is_refused_at_parse_time() {
        let err = toml::from_str::<Config>(
            r#"
            [frontend.scp]
            disabled_services = ["c_gte"]
            "#,
        )
        .expect_err("refused");
        assert!(err.to_string().contains("c_gte"), "{err}");
    }

    #[test]
    fn an_empty_scp_host_is_refused() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dimse"
            [frontend.scp]
            host = ""
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("[frontend.scp] host is empty"), "{err}");
    }

    /// Both frontends on one port: whichever binds second gets EADDRINUSE, so
    /// the symptom is a missing listener rather than an obviously wrong number.
    #[test]
    fn two_listeners_on_one_port_are_refused() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "127.0.0.1"
            port = 8080
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("both listen on port 8080"), "{err}");
    }

    /// A wildcard covers every address on its port, so it collides with a
    /// listener named for one of them.
    #[test]
    fn a_wildcard_collides_with_a_named_address_on_its_port() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "0.0.0.0"
            port = 8080
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("both listen on port 8080"), "{err}");
    }

    /// The admin listener starts before the frontends, so its port is taken
    /// from under them — a mistyped admin port stops the whole instance.
    #[test]
    fn the_admin_ui_may_not_take_a_frontend_port() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "127.0.0.1:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:8080"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("[admin] bind_addr"), "{err}");
    }

    /// Different ports on one host, which is the ordinary arrangement.
    #[test]
    fn listeners_on_different_ports_are_fine() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.scp]
            host = "0.0.0.0"
            port = 11112
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:8443"
            "#,
        );
        assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
    }

    #[test]
    fn c_move_retrieval_without_a_move_aet_is_refused() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_method = "c_move"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("requires move_aet"), "{err}");
    }

    /// The same refusal reached the other way: C-GET switched off leaves
    /// C-MOVE, which needs the listener all the same. The complaint has to say
    /// so, because the operator never chose C-MOVE.
    #[test]
    fn a_disabled_c_get_inherits_the_c_move_requirements() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            disabled_services = ["c_get"]
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("c_get is disabled"), "{err}");
        assert!(err.contains("requires move_aet"), "{err}");
    }

    #[test]
    fn c_move_retrieval_without_a_port_anywhere_is_refused() {
        let base = r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            [backend]
            mode = "dimse"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_method = "c_move"
            move_aet = "GWMOVE"
        "#;
        let err = validate(&parse(base)).unwrap_err().to_string();
        assert!(err.contains("requires move_port"), "{err}");

        // Either way of supplying it is enough.
        let with_port = parse(&format!("{base}
move_port = 11113
"));
        assert!(validate(&with_port).is_ok(), "{:?}", validate(&with_port));
        let ret_convention = parse(&base.replace(r#""GWMOVE""#, r#""RET11113""#));
        assert!(validate(&ret_convention).is_ok(), "{:?}", validate(&ret_convention));
    }

    /// The bind address the gateway would only complain about at startup —
    /// by which time the editor that wrote it is gone and the listener with it.
    #[test]
    fn an_empty_dicomweb_bind_addr_is_refused() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = ""
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("bind_addr is empty"), "{err}");
    }

    #[test]
    fn a_malformed_dicomweb_bind_addr_is_refused() {
        let mut cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            bind_addr = "8080"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("address:port"), "{err}");

        // Not serving HTTP at all, a stale section is not worth refusing over.
        cfg.frontend.mode = FrontendMode::Dimse;
        assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
    }

    #[test]
    fn a_good_dicomweb_bind_addr_parses_to_what_the_server_binds() {
        let cfg = parse(
            r#"
            [frontend.dicomweb]
            bind_addr = "0.0.0.0:8080"
            "#,
        );
        let addr = cfg.frontend.dicomweb.unwrap().socket_addr().expect("parses");
        assert_eq!(addr.port(), 8080);
    }

    #[test]
    fn an_scp_without_any_service_is_refused() {
        let mut cfg = parse(
            r#"
            [frontend]
            mode = "dimse"
            [backend]
            mode = "archive"
            [archive]
            dir = "a"
            "#,
        );
        cfg.frontend.scp.disabled_services = DimseService::ALL.to_vec();
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("every DIMSE service"), "{err}");
        // Not running the SCP at all, the list does not matter.
        cfg.frontend.mode = FrontendMode::DicomWeb;
        cfg.frontend.dicomweb = parse("[frontend.dicomweb]").frontend.dicomweb;
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn send_rs_is_not_a_backend_service() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dimse"
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://pacs"
            disabled_services = ["send_rs"]
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("frontend service"), "{err}");
    }

    #[test]
    fn a_retrieve_uses_the_other_method_while_the_configured_one_is_off() {
        let cfg = |method: &str, disabled: &str| {
            parse(&format!(
                r#"
                [dimse_client]
                host = "pacs"
                port = 104
                calling_ae_title = "GW"
                called_ae_title = "PACS"
                retrieve_method = "{method}"
                disabled_services = [{disabled}]
                "#
            ))
            .dimse_client
            .unwrap()
        };
        assert_eq!(cfg("c_get", "").effective_retrieve_method(), Some(RetrieveMethod::CGet));
        assert_eq!(cfg("c_get", r#""c_get""#).effective_retrieve_method(), Some(RetrieveMethod::CMove));
        assert_eq!(cfg("c_move", r#""c_move""#).effective_retrieve_method(), Some(RetrieveMethod::CGet));
        assert_eq!(cfg("c_get", r#""c_get", "c_move""#).effective_retrieve_method(), None);
    }

    // ── Admin UI ──────────────────────────────────────────────────────────────

    #[test]
    fn admin_ui_is_off_and_loopback_by_default() {
        let cfg = parse("");
        assert!(!cfg.admin.enabled);
        assert_eq!(cfg.admin.bind_addr, "127.0.0.1:8443");
        assert!(cfg.admin.socket_addr().unwrap().ip().is_loopback());
        // A disabled UI refuses nothing; there is nothing to refuse.
        assert!(cfg.admin.listen_refusal().is_none());
    }

    #[test]
    fn a_disabled_admin_ui_offers_no_link() {
        assert_eq!(parse("").admin.browse_url(), None);
    }

    #[test]
    fn a_wildcard_bind_is_offered_as_a_loopback_link() {
        // The regression this guards: offering `http://0.0.0.0:8443` to the
        // desktop, which browsers either refuse or resolve unpredictably.
        let v4 = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:8443"
            "#,
        );
        assert_eq!(v4.admin.browse_url().as_deref(), Some("http://127.0.0.1:8443/"));

        let v6 = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "[::]:8443"
            "#,
        );
        assert_eq!(v6.admin.browse_url().as_deref(), Some("http://[::1]:8443/"));
    }

    #[test]
    fn a_concrete_bind_is_offered_verbatim_and_follows_the_scheme() {
        let plain = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:9000"
            "#,
        );
        assert_eq!(plain.admin.browse_url().as_deref(), Some("http://127.0.0.1:9000/"));

        // With TLS material the link must say https, or the operator meets the
        // raw TLS alert bytes in the browser instead of a login page.
        let dir = tempfile::tempdir().expect("tempdir");
        let cert = dir.path().join("admin.pem");
        let key = dir.path().join("admin.key");
        std::fs::write(&cert, "x").expect("cert");
        std::fs::write(&key, "x").expect("key");
        let secure = parse(&format!(
            r#"
            [admin]
            enabled = true
            bind_addr = "10.0.0.5:8443"
            tls_cert = '{}'
            tls_key = '{}'
            [[admin.users]]
            name = "ops"
            password_hash = "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$hash"
            "#,
            cert.display(),
            key.display()
        ));
        assert_eq!(secure.admin.browse_url().as_deref(), Some("https://10.0.0.5:8443/"));
    }

    #[test]
    fn a_malformed_bind_addr_offers_no_link_rather_than_a_broken_one() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "not-an-address"
            "#,
        );
        assert_eq!(cfg.admin.browse_url(), None);
    }

    #[test]
    fn admin_ui_on_loopback_needs_no_tls_or_accounts() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "127.0.0.1:9000"
            "#,
        );
        assert!(cfg.admin.listen_refusal().is_none());
    }

    #[test]
    fn admin_ui_off_loopback_is_refused_without_tls() {
        let cfg = parse(
            r#"
            # Frontend TLS is present and must not count: the admin listener
            # needs material of its own before it may leave loopback.
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            "#,
        );
        let reason = cfg.admin.listen_refusal().expect("must refuse");
        assert!(reason.contains("requires TLS"), "{reason}");
    }

    #[test]
    fn admin_ui_off_loopback_is_refused_without_an_account() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "192.168.1.10:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            "#,
        );
        let reason = cfg.admin.listen_refusal().expect("must refuse");
        assert!(reason.contains("[[admin.users]]"), "{reason}");
    }

    /// The opt-out waives the account, not TLS: a test network gets a UI
    /// without a login, but still not a plain-HTTP one.
    #[test]
    fn admin_ui_off_loopback_may_waive_the_account_but_not_tls() {
        let without_tls = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_login = true
            "#,
        );
        let reason = without_tls.admin.listen_refusal().expect("must refuse");
        assert!(reason.contains("requires TLS"), "{reason}");

        let with_tls = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            allow_network_without_login = true
            "#,
        );
        assert!(with_tls.admin.listen_refusal().is_none());
    }

    /// Each waiver lifts only its own requirement: without TLS but with the
    /// account requirement still in force, the listener is still refused.
    #[test]
    fn admin_ui_off_loopback_may_waive_tls_independently_of_the_account() {
        let tls_only = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_tls = true
            "#,
        );
        let reason = tls_only.admin.listen_refusal().expect("must refuse");
        assert!(reason.contains("[[admin.users]]"), "{reason}");

        let both = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "0.0.0.0:9000"
            allow_network_without_tls = true
            allow_network_without_login = true
            "#,
        );
        assert!(both.admin.listen_refusal().is_none());
        assert_eq!(both.admin.scheme(), "http");
    }

    /// With TLS and an account, a network-reachable admin port is allowed:
    /// both gates the payload needs are in place.
    #[test]
    fn admin_ui_off_loopback_is_allowed_with_tls_and_an_account() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "192.168.1.10:9000"
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"

            [[admin.users]]
            name = "operator"
            password_hash = "$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA"
            "#,
        );
        assert!(cfg.admin.listen_refusal().is_none());
    }

    /// Enabling the UI on an instance that already has frontend TLS must not
    /// turn the admin port into HTTPS behind the operator's back: a browser
    /// sent to `http://` on a TLS listener gets a TLS alert, which renders as
    /// line noise rather than as any kind of diagnosis.
    #[test]
    fn admin_ui_does_not_inherit_the_frontend_certificate() {
        let cfg = parse(
            r#"
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            "#,
        );
        assert!(cfg.admin.tls_material().is_none());
        assert_eq!(cfg.admin.scheme(), "http");

        let own = parse(
            r#"
            [frontend]
            tls_cert = "frontend.pem"
            tls_key  = "frontend-key.pem"

            [admin]
            enabled = true
            tls_cert = "admin.pem"
            tls_key  = "admin-key.pem"
            "#,
        );
        let (cert, key) = own.admin.tls_material().expect("its own pair");
        assert_eq!(cert, Path::new("admin.pem"));
        assert_eq!(key, Path::new("admin-key.pem"));
        assert_eq!(own.admin.scheme(), "https");
    }

    /// A half-configured pair is not TLS: one path without the other must not
    /// silently produce a plaintext listener the operator believes is secured.
    #[test]
    fn admin_tls_needs_both_halves() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            tls_cert = "admin.pem"
            "#,
        );
        assert!(cfg.admin.tls_material().is_none());
        assert_eq!(cfg.admin.scheme(), "http");
    }

    #[test]
    fn admin_certificate_is_anchored_at_the_config_file() {
        let mut cfg = parse(
            r#"
            [admin]
            enabled = true
            tls_cert = "certs/admin.pem"
            tls_key  = "certs/admin-key.pem"
            "#,
        );
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
        assert_eq!(
            cfg.admin.tls_cert.as_deref(),
            Some(Path::new("/srv/gateways/certs/admin.pem"))
        );
        assert_eq!(
            cfg.admin.tls_key.as_deref(),
            Some(Path::new("/srv/gateways/certs/admin-key.pem"))
        );
    }

    #[test]
    fn a_malformed_admin_bind_addr_refuses_the_listener_not_the_gateway() {
        let cfg = parse(
            r#"
            [admin]
            enabled = true
            bind_addr = "not-an-address"
            "#,
        );
        // `validate` says nothing about it: DICOM service must not depend on
        // the UI being configured correctly.
        let complaint = validate(&cfg).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!complaint.contains("admin"), "{complaint}");
        assert!(!complaint.contains("bind_addr"), "{complaint}");
        let reason = cfg.admin.listen_refusal().expect("must refuse");
        assert!(reason.contains("bind_addr"), "{reason}");
    }

    // ── Log rotation limits ───────────────────────────────────────────────────

    #[test]
    fn log_sizes_parse_as_text_or_bytes() {
        assert_eq!(parse_size("10MB").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size(" 512 kb ").unwrap(), 512 * 1024);
        assert_eq!(parse_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert_eq!(parse_size("0").unwrap(), 0);

        assert!(parse_size("10 furlongs").is_err());
        assert!(parse_size("MB").is_err());
        assert!(parse_size("99999999999999999999GB").is_err());

        let cfg = parse(
            r#"
            [log]
            max_file_size = 4096
        "#,
        );
        assert_eq!(cfg.log.max_file_size, 4096);
    }

    /// An upgraded config that predates these keys must come up bounded, not
    /// unlimited — that is the whole point of the defaults.
    #[test]
    fn omitted_rotation_keys_fall_back_to_bounded_defaults() {
        let cfg = parse(
            r#"
            [log]
            file = true
        "#,
        );
        assert_eq!(cfg.log.max_file_size, 10 * 1024 * 1024);
        assert_eq!(cfg.log.retain_days, 30);
        assert_eq!(cfg.log.max_files, 100);

        // Same story when `[log]` is absent altogether and `Default` supplies
        // the section.
        let cfg = parse("[frontend]\n");
        assert_eq!(cfg.log.max_file_size, 10 * 1024 * 1024);
        assert_eq!(cfg.log.retain_days, 30);
    }

    // ── Concurrency limits ────────────────────────────────────────────────────

    #[test]
    fn per_peer_association_cap_defaults_to_elastic() {
        // A fixed fraction would penalise the ordinary case of one client
        // working alone — exactly the case that should run fastest.
        let scp = parse("[frontend.scp]
max_associations = 200
").frontend.scp;
        assert_eq!(scp.peer_cap(), PeerCap::Elastic { total: 200 });
    }

    #[test]
    fn per_peer_association_cap_is_explicitly_settable_and_disablable() {
        let scp = parse("[frontend.scp]
max_associations_per_peer = 3
").frontend.scp;
        assert_eq!(scp.peer_cap(), PeerCap::Fixed(3));

        let scp = parse("[frontend.scp]
max_associations_per_peer = 0
").frontend.scp;
        assert_eq!(scp.peer_cap(), PeerCap::Unlimited, "0 opts out of the per-peer cap");
    }

    #[test]
    fn scp_idle_timeout_defaults_on_and_zero_disables_it() {
        let scp = parse("[frontend.scp]
").frontend.scp;
        assert_eq!(scp.idle_timeout(), Some(std::time::Duration::from_secs(300)));

        let scp = parse("[frontend.scp]
idle_timeout_secs = 0
").frontend.scp;
        assert_eq!(scp.idle_timeout(), None);
    }

    #[test]
    fn dicomweb_request_limits_default_to_an_elastic_per_client_share() {
        let cfg = parse(
            "[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
max_concurrent_requests = 100
",
        );
        let fe = cfg.frontend.dicomweb.unwrap();
        assert_eq!(fe.request_limit(), Some(100));
        assert_eq!(fe.per_client_cap(), Some(PeerCap::Elastic { total: 100 }));
    }

    #[test]
    fn disabling_the_global_request_cap_disables_the_per_client_one() {
        // A per-client cap without a global cap bounds nothing once enough
        // distinct clients connect, so it must not survive on its own.
        let cfg = parse(
            "[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
             max_concurrent_requests = 0
max_concurrent_requests_per_client = 5
",
        );
        let fe = cfg.frontend.dicomweb.unwrap();
        assert_eq!(fe.request_limit(), None);
        assert_eq!(fe.per_client_cap(), None);
    }

    #[test]
    fn dicomweb_request_caps_default_when_the_section_omits_them() {
        let cfg = parse("[frontend.dicomweb]
bind_addr = \"0.0.0.0:8080\"
");
        let fe = cfg.frontend.dicomweb.unwrap();
        assert_eq!(fe.max_concurrent_requests, 100);
        assert_eq!(fe.per_client_cap(), Some(PeerCap::Elastic { total: 100 }));
    }

    #[test]
    fn private_sop_class_keys_default_off_and_their_uids_are_checked() {
        let cfg = parse("");
        assert!(cfg.frontend.scp.extra_sop_classes.is_empty());
        assert!(!cfg.frontend.scp.accept_unknown_sop_classes);

        let cfg = parse("[frontend.scp]
extra_sop_classes = [\"1.2.826.0.1.3680043.2.1234.5.1\"]
accept_unknown_sop_classes = true
");
        assert_eq!(cfg.frontend.scp.extra_sop_classes, ["1.2.826.0.1.3680043.2.1234.5.1"]);
        assert!(cfg.frontend.scp.accept_unknown_sop_classes);

        assert!(is_valid_uid("1.2.826.0.1.3680043.2.1234.5.1"));
        for bad in ["", "1..2", ".1.2", "1.2.", "1.2.x", "1.2 3", "1".repeat(65).as_str()] {
            assert!(!is_valid_uid(bad), "{bad:?}");
        }
    }

    #[test]
    fn compressed_transfer_syntaxes_default_to_rle_and_accept_only_rle() {
        let cfg = parse("");
        assert_eq!(cfg.frontend.scp.compressed_transfer_syntaxes, ["1.2.840.10008.1.2.5"]);
        assert_eq!(ScpConfig::default().compressed_transfer_syntaxes, ["1.2.840.10008.1.2.5"]);
        let cfg = parse("[frontend.scp]\ncompressed_transfer_syntaxes = []\n");
        assert!(cfg.frontend.scp.compressed_transfer_syntaxes.is_empty(), "[] turns them off");

        let with = |uid: &str| {
            parse(&format!(
                "[frontend.scp]\ncompressed_transfer_syntaxes = [\"{uid}\"]\n[archive]\ndir = \"a\"\n"
            ))
        };
        let cfg = with("1.2.840.10008.1.2.5");
        assert_eq!(cfg.frontend.scp.compressed_transfer_syntaxes, ["1.2.840.10008.1.2.5"]);
        validate(&cfg).unwrap();

        // JPEG Lossless SV1, JPEG Baseline (lossy), malformed.
        for (uid, expect) in [
            ("1.2.840.10008.1.2.4.70", "not supported"),
            ("1.2.840.10008.1.2.4.50", "not supported"),
            ("1.2..840", "not a valid UID"),
        ] {
            let cfg = with(uid);
            let err = validate(&cfg).unwrap_err().to_string();
            assert!(err.contains(expect) && err.contains("compressed_transfer_syntaxes"), "{uid}: {err}");
        }
    }

    #[test]
    fn cmove_associations_default_to_five_and_a_destination_overrides_them() {
        let cfg = parse("[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104
");
        assert_eq!(cfg.frontend.scp.cmove_associations, 5);
        assert_eq!(cfg.move_destinations[0].max_associations, None);
        assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 5);

        let cfg = parse("[frontend.scp]
cmove_associations = 3

[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104
max_associations = 8

[[move_destinations]]
ae_title = \"OTHER\"
host = \"h\"
port = 105
");
        assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 8);
        assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[1]), 3);
    }

    #[test]
    fn zero_cmove_associations_behave_as_one() {
        let cfg = parse("[frontend.scp]
cmove_associations = 0

[[move_destinations]]
ae_title = \"WS\"
host = \"h\"
port = 104

[[move_destinations]]
ae_title = \"OTHER\"
host = \"h\"
port = 105
max_associations = 0
");
        assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[0]), 1);
        assert_eq!(cmove_associations(&cfg.frontend.scp, &cfg.move_destinations[1]), 1);
    }

    #[test]
    fn backend_acquire_timeouts_default_on_and_zero_waits_forever() {
        // 0 restores the pre-timeout behaviour (wait indefinitely) rather than
        // meaning "fail immediately", which would break every busy gateway.
        let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
");
        let dc = cfg.dimse_client.unwrap();
        assert_eq!(dc.acquire_timeout(), Some(std::time::Duration::from_secs(300)));
        // The same default as `frontend.scp.max_pdu_length`: what the gateway
        // accepts as an SCP is what it asks for as an SCU.
        assert_eq!(dc.max_pdu_length, 262_144);

        let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
                         max_pdu_length = 32762
");
        assert_eq!(cfg.dimse_client.unwrap().max_pdu_length, 32_762);

        let cfg = parse("[dimse_client]
host = \"p\"
port = 104
                         calling_ae_title = \"A\"
called_ae_title = \"B\"
                         acquire_timeout_secs = 0
");
        assert_eq!(cfg.dimse_client.unwrap().acquire_timeout(), None);

        let cfg = parse("[dicomweb]
base_url = \"http://x/dicomweb\"
acquire_timeout_secs = 45
");
        assert_eq!(
            cfg.dicomweb.unwrap().acquire_timeout(),
            Some(std::time::Duration::from_secs(45))
        );
    }

    // ── Instance path resolution ──────────────────────────────────────────────

    #[test]
    fn relative_paths_anchor_at_the_config_directory() {
        // The bug this guards: under systemd the working directory is `/`, and
        // under the Windows SCM it is System32 — neither has any relation to
        // the deployment folder the operator installed from.
        let mut cfg = parse(
            r#"
            [archive]
            dir = "./dicom-archive"
            [log]
            file = true
        "#,
        );
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));

        assert_eq!(
            cfg.archive.as_ref().unwrap().dir,
            PathBuf::from("/srv/gateways/./dicom-archive")
        );
        assert_eq!(cfg.log.dir, Some(PathBuf::from("/srv/gateways/logs")));
    }

    #[test]
    fn absolute_paths_are_left_alone() {
        let mut cfg = parse(
            r#"
            [archive]
            dir = "/var/lib/dicom/archive"
            [log]
            dir = "/var/log/dicom"
        "#,
        );
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));

        assert_eq!(
            cfg.archive.as_ref().unwrap().dir,
            PathBuf::from("/var/lib/dicom/archive")
        );
        assert_eq!(cfg.log.dir, Some(PathBuf::from("/var/log/dicom")));
    }

    #[test]
    fn a_bare_config_name_keeps_todays_cwd_relative_behaviour() {
        // `dicom-gateway --config config.toml run` from the deployment folder
        // must resolve exactly as it did before this change.
        let mut cfg = parse("[archive]\ndir = \"./dicom-archive\"\n");
        resolve_paths(&mut cfg, Path::new("config.toml"));

        assert_eq!(
            cfg.archive.as_ref().unwrap().dir,
            PathBuf::from("./dicom-archive")
        );
        assert_eq!(cfg.log.dir, Some(PathBuf::from("./logs")));
    }

    #[test]
    fn audit_repository_defaults_to_a_per_instance_db() {
        let mut cfg = parse("[atna.repository]\n");
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
        let repo = cfg.audit_repository().expect("enabled by default");
        assert_eq!(repo.db.as_deref(), Some(Path::new("/srv/gateways/audit/archive.db")));
        assert_eq!(repo.max_message, 65536);
        assert_eq!(repo.retain_days, 2190);
    }

    #[test]
    fn audit_repository_db_is_anchored_at_the_config() {
        let mut cfg = parse("[atna.repository]\ndb = \"logs/audit.db\"\n");
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
        assert_eq!(
            cfg.audit_repository().and_then(|r| r.db.as_deref()),
            Some(Path::new("/srv/gateways/logs/audit.db"))
        );
    }

    #[test]
    fn audit_repository_off_unless_configured_or_enabled() {
        assert!(parse("").audit_repository().is_none());
        assert!(parse("[atna.repository]\nenabled = false\n").audit_repository().is_none());
    }

    #[test]
    fn audit_repository_max_message_below_rfc_5425_minimum_fails_validate() {
        let err = validate(&parse("[atna.repository]\nmax_message = 100\n")).unwrap_err().to_string();
        assert!(err.contains("max_message"), "{err}");
    }

    #[test]
    fn audit_sender_defaults_and_anchoring() {
        let mut cfg = parse("[atna.audit]\nhost = \"arr\"\ntls_ca_cert = \"pki/arr.pem\"\n");
        resolve_paths(&mut cfg, Path::new("/srv/gateways/archive.toml"));
        let sender = cfg.audit_sender().expect("enabled by default");
        assert_eq!((sender.transport, sender.port()), (AuditTransport::Tls, 6514));
        assert_eq!(sender.spool_dir.as_deref(), Some(Path::new("/srv/gateways/audit/archive-spool")));
        assert_eq!(sender.tls_ca_cert.as_deref(), Some(Path::new("/srv/gateways/pki/arr.pem")));
        assert_eq!(parse("[atna.audit]\nhost = \"arr\"\ntransport = \"udp\"\n").audit_sender().unwrap().port(), 514);
        assert!(parse("[atna.audit]\nenabled = false\n").audit_sender().is_none());
    }

    #[test]
    fn audit_sender_needs_a_host_and_a_whole_client_identity() {
        let err = validate(&parse("[atna.audit]\n")).unwrap_err().to_string();
        assert!(err.contains("host"), "{err}");
        let err = validate(&parse("[atna.audit]\nhost = \"arr\"\ntls_client_cert = \"a.pem\"\n")).unwrap_err().to_string();
        assert!(err.contains("tls_client_key"), "{err}");
        let unused = validate(&parse("[atna.audit]\nenabled = false\n")).err().map(|e| e.to_string());
        assert!(!unused.is_some_and(|e| e.contains("atna")), "an unused section is not checked");
    }

    // ── Audit receiver (plan 44 part B) ─────────────────────────────────────

    #[test]
    fn ip_networks_match_their_addresses() {
        let net: IpNetwork = "10.20.0.0/16".parse().unwrap();
        assert!(net.contains("10.20.3.4".parse().unwrap()));
        assert!(!net.contains("10.21.0.1".parse().unwrap()));
        assert!(net.contains("::ffff:10.20.0.9".parse().unwrap()), "an IPv4-mapped address is its IPv4 address");
        assert!(!net.contains("fd00::1".parse().unwrap()));
        let one: IpNetwork = "192.0.2.7".parse().unwrap();
        assert!(one.contains("192.0.2.7".parse().unwrap()) && !one.contains("192.0.2.8".parse().unwrap()));
        let v6: IpNetwork = "fd00::/8".parse().unwrap();
        assert!(v6.contains("fd12::1".parse().unwrap()));
        let all: IpNetwork = "0.0.0.0/0".parse().unwrap();
        assert!(all.contains("203.0.113.1".parse().unwrap()));
        for bad in ["10.0.0.0/33", "host/8", "10.0.0.0/x"] {
            assert!(bad.parse::<IpNetwork>().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_audit_receiver_is_checked() {
        let err = |text: &str| validate(&parse(text)).unwrap_err().to_string();
        assert!(err("[atna.repository]\nlisten_tls = \"6514\"\n").contains("listen_tls"));
        assert!(err("[atna.repository]\nlisten_udp = \"0.0.0.0:514\"\nallowed_networks = [\"10/8\"]\n").contains("allowed_networks"));
        let e = err("[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n");
        assert!(e.contains("tls_cert"), "{e}");

        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = tls_material(dir.path());
        let tls = format!("[frontend]\ntls_cert = '{}'\ntls_key = '{}'\n", cert.display(), key.display());
        let e = err(&format!("{tls}[archive]\ndir = 'a'\n[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n"));
        assert!(e.contains("tls_client_ca"), "{e}");
        let ok = format!("{tls}tls_client_ca = '{}'\n[archive]\ndir = 'a'\n[atna.repository]\nlisten_tls = \"0.0.0.0:6514\"\n", cert.display());
        validate(&parse(&ok)).expect("a TLS receiver with the frontend's certificate and client CA");

        // Forwarding into its own listener.
        let e = err(&format!("{ok}[atna.audit]\nhost = \"localhost\"\ntls_ca_cert = 'ca.pem'\n"));
        assert!(e.contains("forwarded to themselves"), "{e}");
        validate(&parse(&format!("{ok}[atna.audit]\nhost = \"arr.example.org\"\n"))).expect("another ARR");
        validate(&parse(&format!("{ok}[atna.audit]\nhost = \"localhost\"\nport = 6515\n"))).expect("another port");
    }

    #[test]
    fn strict_mode_refuses_the_udp_receiver() {
        let cfg = parse("[atna]\nenforce = true\n[atna.repository]\nlisten_udp = \"0.0.0.0:514\"\n");
        assert!(atna_refusals(&cfg).iter().any(|r| r.contains("listen_udp")));
    }

    /// Every PHI-carrying connection of this gateway, mutually authenticated.
    const STRICT: &str = r#"
[frontend]
mode = "both"
tls_cert = "gw.pem"
tls_key = "gw.key"
tls_client_ca = "ca.pem"
tls_client_auth_dimse = "required"
tls_client_auth_dicomweb = "required"
[frontend.dicomweb]
bind_addr = "0.0.0.0:443"
[backend]
mode = "archive"
[archive]
dir = "archive"
[[move_destinations]]
ae_title = "WS1"
host = "ws1"
port = 104
tls_server_name = "ws1"
tls_client_cert = "gw.pem"
tls_client_key = "gw.key"
[atna]
enforce = true
[atna.audit]
host = "arr"
tls_ca_cert = "arr-ca.pem"
"#;

    #[test]
    fn a_fully_mutual_tls_configuration_meets_strict_mode() {
        assert_eq!(atna_refusals(&parse(STRICT)), Vec::<String>::new());
    }

    #[test]
    fn strict_mode_names_every_connection_that_is_not_mutual_tls() {
        let lax = STRICT
            .replace("tls_client_auth_dimse = \"required\"", "tls_client_auth_dimse = \"optional\"")
            .replace("tls_server_name = \"ws1\"\n", "")
            .replace("tls_ca_cert = \"arr-ca.pem\"", "transport = \"udp\"");
        let refusals = atna_refusals(&parse(&lax));
        assert_eq!(refusals.len(), 3, "{refusals:#?}");
        for key in ["tls_client_auth_dimse", "WS1 has no TLS", "udp"] {
            assert!(refusals.iter().any(|r| r.contains(key)), "{key} missing from {refusals:#?}");
        }
        let err = validate(&parse(&lax)).unwrap_err().to_string();
        assert!(err.contains("ITI-19") && err.contains("tls_client_auth_dimse"), "{err}");
    }

    #[test]
    fn strict_mode_covers_the_backends_admin_and_browser() {
        let cfg = parse(
            "[frontend]\nmode = \"dicom_web\"\n[backend]\nmode = \"dicom_web\"\n\
             [dicomweb]\nbase_url = \"http://pacs/dicomweb\"\n\
             [admin]\nenabled = true\nbind_addr = \"0.0.0.0:8443\"\n[atna]\nenforce = true\n",
        );
        let refusals = atna_refusals(&cfg).join("\n");
        for key in ["base_url is not https", "[dicomweb] has no client certificate", "[admin] tls_cert", "require_client_cert"] {
            assert!(refusals.contains(key), "{key} missing from\n{refusals}");
        }
        let browser = parse("[archive]\ndir = \"a\"\nbrowser = true\nbrowser_bind_addr = \"0.0.0.0:8090\"\n");
        assert!(atna_refusals(&browser).iter().any(|r| r.contains("archive browser")));
    }

    /// The strict-mode examples of the manual (`doc/manual/05_tls.md`, "A
    /// complete example") pass `validate` under `enforce`: the archive one
    /// as printed, the gateway one with its backend section in place of the
    /// archive's and one frontend.
    #[test]
    fn the_manuals_strict_mode_examples_pass() {
        let page = include_str!("../doc/manual/05_tls.md").replace("\r\n", "\n");
        let section = &page[page.find("### A complete example").expect("the section")..];
        let blocks: Vec<&str> = section
            .split("```toml\n")
            .skip(1)
            .take(2)
            .map(|b| &b[..b.find("```").expect("a closed block")])
            .collect();
        // The certificates and keys the examples name, under pki/.
        let dir = tempfile::tempdir().unwrap();
        let pki = dir.path().join("pki");
        std::fs::create_dir(&pki).unwrap();
        for (cert, key) in [("gateway.pem", "gateway.key"), ("admin.pem", "admin.key"), ("site-ca.pem", "site-ca.key"), ("operators-ca.pem", "operators-ca.key")] {
            let made = tempfile::tempdir().unwrap();
            let (c, k) = tls_material(made.path());
            std::fs::copy(c, pki.join(cert)).unwrap();
            std::fs::copy(k, pki.join(key)).unwrap();
        }
        let config_path = dir.path().join("gateway.toml");
        let load = |text: &str| {
            let mut cfg = parse(text);
            resolve_paths(&mut cfg, &config_path);
            cfg
        };

        let archive = load(blocks[0]);
        assert!(archive.atna.enforce);
        assert_eq!(atna_refusals(&archive), Vec::<String>::new());
        validate(&archive).expect("the archive example");

        let gateway = blocks[0]
            .replace("mode                     = \"both\"", "mode                     = \"dicom_web\"")
            .replace("[backend]\nmode = \"archive\"\n\n[archive]\ndir = \"archive\"\n", blocks[1]);
        let gateway = load(&gateway);
        assert_eq!(gateway.backend.mode, BackendMode::DicomWeb);
        assert_eq!(atna_refusals(&gateway), Vec::<String>::new());
        validate(&gateway).expect("the gateway example");
    }

    #[test]
    fn without_enforce_nothing_new_is_refused() {
        let lax = STRICT.replace("enforce = true", "enforce = false").replace("tls_ca_cert = \"arr-ca.pem\"", "transport = \"udp\"");
        let err = validate(&parse(&lax)).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!err.contains("ITI-19"), "{err}");
    }

    /// Strict mode needs no TLS version rule because no mode goes below
    /// TLS 1.2 (BCP 195). A mode that did would have to add one.
    #[test]
    fn every_tls_version_mode_meets_the_tls_1_2_floor() {
        for mode in [FrontendTlsVersionMode::Tls13, FrontendTlsVersionMode::Tls13WithFallback12, FrontendTlsVersionMode::Tls12] {
            for v in mode.protocol_versions() {
                assert!(
                    matches!(v.version, rustls::ProtocolVersion::TLSv1_2 | rustls::ProtocolVersion::TLSv1_3),
                    "{} allows {:?}",
                    mode.as_str(),
                    v.version
                );
            }
        }
    }

    #[test]
    fn instance_name_is_the_config_stem() {
        assert_eq!(instance_name(Path::new("/srv/gw/archive.toml")), "archive");
        assert_eq!(instance_name(Path::new("gateway.toml")), "gateway");
        assert_eq!(instance_name(Path::new("/")), "dicom-gateway");
    }

    #[test]
    fn omitted_log_section_still_gets_working_defaults() {
        // `#[serde(default)]` on the field would otherwise hand back a derived
        // `Default` that ignores the per-field serde defaults, leaving the log
        // level empty and the ring buffer off.
        let cfg = parse("");
        assert_eq!(cfg.log.level, "info");
        assert!(cfg.log.ring_buffer);
        assert!(cfg.observe.enabled);
        assert!(!cfg.observe.allow_control);
    }

    // ── Defaults ──────────────────────────────────────────────────────────────

    #[test]
    fn empty_toml_parses_to_defaults() {
        let cfg = parse("");
        assert_eq!(cfg.frontend.mode, FrontendMode::Dimse);
        assert_eq!(cfg.backend.mode, BackendMode::Archive);
        assert_eq!(cfg.frontend.scp.ae_title, "DICOM-GATEWAY");
        assert_eq!(cfg.frontend.scp.port, 11112);
        assert_eq!(cfg.frontend.scp.max_pdu_length, 262_144);
        assert_eq!(cfg.frontend.scp.max_associations, 10);
        assert!(cfg.dicomweb.is_none());
        assert!(cfg.archive.is_none());
        assert!(cfg.dimse_client.is_none());
    }

    #[test]
    fn default_config_fails_validate_missing_archive() {
        // Default: backend.mode = archive but no [archive] section.
        assert!(validate(&parse("")).is_err());
    }

    // ── backend.mode = "archive" ──────────────────────────────────────────────

    #[test]
    fn dimse_frontend_archive_backend_validates_ok() {
        let cfg = parse(
            r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn archive_changes_defaults_to_on_with_a_bounded_window() {
        let cfg = parse(
            r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        let arc = cfg.archive.as_ref().unwrap();
        assert!(arc.changes, "the feed is on by default where the archive runs");
        assert_eq!(arc.changes_retain, 100_000, "retention is bounded by default");
    }

    #[test]
    fn archive_changes_can_be_disabled_and_made_unbounded() {
        let cfg = parse(
            r#"
            [archive]
            dir = "/tmp/dicom"
            changes = false
            changes_retain = 0
            "#,
        );
        let arc = cfg.archive.as_ref().unwrap();
        assert!(!arc.changes);
        assert_eq!(arc.changes_retain, 0);
    }

    #[test]
    fn archive_allow_delete_defaults_to_true() {
        let cfg = parse(
            r#"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        assert!(cfg.archive.as_ref().unwrap().allow_delete);

        let cfg = parse(
            r#"
            [archive]
            dir = "/tmp/dicom"
            allow_delete = false
            "#,
        );
        assert!(!cfg.archive.as_ref().unwrap().allow_delete);
    }

    // ── backend.mode = "dicom_web" ─────────────────────────────────────────────

    #[test]
    fn dimse_frontend_dicomweb_backend_validates_ok() {
        let cfg = parse(
            r#"
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://localhost:8080"
            "#,
        );
        assert_eq!(cfg.backend.mode, BackendMode::DicomWeb);
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn dicomweb_backend_without_section_fails_validate() {
        let cfg = parse(
            r#"
            [backend]
            mode = "dicom_web"
            "#,
        );
        assert!(validate(&cfg).is_err());
    }

    // ── frontend.mode = "both" ────────────────────────────────────────────────

    #[test]
    fn both_mode_without_archive_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            "#,
        );
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn both_mode_with_archive_and_dicomweb_validates_ok() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn both_mode_with_non_archive_backend_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "both"
            [frontend.dicomweb]
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "http://localhost:8080"
            "#,
        );
        assert!(validate(&cfg).is_err());
    }

    // ── frontend.mode = "dicom_web" ────────────────────────────────────────────

    #[test]
    fn dicomweb_frontend_without_dicomweb_section_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dicom_web"
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        assert!(validate(&cfg).is_err());
    }

    // ── DICOMweb → DICOMweb (plan 30) ─────────────────────────────────────────

    fn relay_config(base_url: &str, frontend: &str) -> Config {
        parse(&format!(
            r#"
            [frontend]
            mode = "dicom_web"
            [frontend.dicomweb]
            {frontend}
            [backend]
            mode = "dicom_web"
            [dicomweb]
            base_url = "{base_url}"
            "#
        ))
    }

    #[test]
    fn a_dicomweb_frontend_takes_a_dicomweb_backend_without_dimse_client() {
        let cfg = relay_config("https://pacs.example.org/dicomweb", "");
        validate(&cfg).unwrap();
        let mut no_section = cfg.clone();
        no_section.dicomweb = None;
        let err = validate(&no_section).unwrap_err().to_string();
        assert!(err.contains("[dicomweb]"), "{err}");
    }

    #[test]
    fn a_dicomweb_backend_pointing_at_its_own_listener_is_refused() {
        for url in [
            "http://127.0.0.1:8080/dicomweb",
            "http://localhost:8080/dicomweb/",
            "http://[::1]:8080/dicomweb/studies",
            "http://0.0.0.0:8080/dicomweb",
        ] {
            let err = validate(&relay_config(url, "")).unwrap_err().to_string();
            assert!(err.contains("own DICOMweb listener"), "{url}: {err}");
        }
        let bound = relay_config("http://10.1.2.3:9000/dicomweb", r#"bind_addr = "10.1.2.3:9000""#);
        assert!(validate(&bound).is_err(), "the bound address is local too");
        let public = relay_config(
            "https://Gateway.example.org/dicomweb/",
            r#"public_url = "https://gateway.example.org/dicomweb""#,
        );
        let err = validate(&public).unwrap_err().to_string();
        assert!(err.contains("public_url"), "{err}");
    }

    #[test]
    fn another_port_or_path_on_the_same_host_is_another_server() {
        for url in [
            "http://127.0.0.1:8081/dicomweb",
            "http://localhost:8042/dicom-web",
            "http://localhost:8080/other",
            "http://localhost/dicomweb",
            "https://pacs.example.org:8080/dicomweb",
        ] {
            validate(&relay_config(url, "")).unwrap_or_else(|e| panic!("{url}: {e}"));
        }
        let public = relay_config(
            "https://pacs.example.org/dicomweb",
            r#"public_url = "https://gateway.example.org/dicomweb""#,
        );
        validate(&public).unwrap();
    }

    #[test]
    fn retrieve_cache_keys_are_shared_by_both_backends() {
        let cfg = parse(
            r#"
            [dimse_client]
            host = "pacs"
            port = 104
            calling_ae_title = "GW"
            called_ae_title = "PACS"
            retrieve_cache_max_bytes = 1000
            [dicomweb]
            base_url = "http://pacs"
            retrieve_cache = false
            retrieve_cache_idle_secs = 5
            "#,
        );
        let dimse = &cfg.dimse_client.unwrap().cache;
        assert!(dimse.retrieve_cache);
        assert_eq!((dimse.retrieve_cache_max_bytes, dimse.retrieve_cache_idle_secs), (1000, 600));
        let dicomweb = &cfg.dicomweb.unwrap().cache;
        assert!(!dicomweb.retrieve_cache);
        assert_eq!((dicomweb.retrieve_cache_idle_secs, dicomweb.retrieve_cache_max_age_secs), (5, 3600));
    }

    // ── Invalid TOML ──────────────────────────────────────────────────────────

    #[test]
    fn invalid_frontend_mode_string_returns_parse_error() {
        assert!(toml::from_str::<Config>(r#"[frontend]
mode = "foobar""#).is_err());
    }

    #[test]
    fn invalid_backend_mode_string_returns_parse_error() {
        assert!(toml::from_str::<Config>(r#"[backend]
mode = "foobar""#).is_err());
    }

    // ── DicomWebConfig TLS inference ──────────────────────────────────────────

    #[test]
    fn dicomweb_config_https_url_implies_tls() {
        let cfg = DicomWebConfig {
            base_url: "https://server.example.com/wado".to_string(),
            use_tls: None,
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        assert!(cfg.use_tls_enabled());
    }

    #[test]
    fn dicomweb_config_http_url_does_not_imply_tls() {
        let cfg = DicomWebConfig {
            base_url: "http://server.example.com/wado".to_string(),
            use_tls: None,
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        assert!(!cfg.use_tls_enabled());
    }

    #[test]
    fn dicomweb_config_use_tls_true_overrides_http_url() {
        let cfg = DicomWebConfig {
            base_url: "http://server.example.com".to_string(),
            use_tls: Some(true),
            tls_server_name: None,
            tls_ca_cert: None,
            tls_client_cert: None,
            tls_client_key: None,
            auth_token: None,
            parallel_retrieve_threshold: None,
            max_parallel_connections: 20,
            acquire_timeout_secs: 300,
            disabled_services: Vec::new(),
            encoding: Default::default(),
            cache: crate::config::RetrieveCacheConfig::off(),
        };
        assert!(cfg.use_tls_enabled());
    }

    // ── Frontend client-certificate authentication (mTLS) ─────────────────────

    #[test]
    fn client_auth_defaults_to_off() {
        let cfg = parse("");
        assert_eq!(cfg.frontend.tls_client_auth_dimse, FrontendClientAuthMode::Off);
        assert_eq!(cfg.frontend.tls_client_auth_dicomweb, FrontendClientAuthMode::Off);
        assert!(cfg.frontend.tls_client_ca.is_none());
    }

    #[test]
    fn client_auth_modes_parse() {
        let cfg = parse(
            r#"
            [frontend]
            tls_client_auth_dimse = "required"
            tls_client_auth_dicomweb = "optional"
            tls_client_ca = "/pki/clients-ca.pem"
            "#,
        );
        assert_eq!(cfg.frontend.tls_client_auth_dimse, FrontendClientAuthMode::Required);
        assert_eq!(cfg.frontend.tls_client_auth_dicomweb, FrontendClientAuthMode::Optional);
        assert!(cfg.frontend.tls_client_auth_dimse.enabled());
        assert!(!FrontendClientAuthMode::Off.enabled());
    }

    #[test]
    fn client_auth_without_client_ca_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            tls_cert = "/pki/server.pem"
            tls_key = "/pki/server.key"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("tls_client_ca"), "{err}");
    }

    #[test]
    fn client_auth_without_tls_material_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            tls_client_ca = "/pki/clients-ca.pem"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("tls_cert"), "{err}");
    }

    #[test]
    fn client_auth_with_listener_tls_disabled_fails_validate() {
        let cfg = parse(
            r#"
            [frontend]
            tls_cert = "/pki/server.pem"
            tls_key = "/pki/server.key"
            tls_dimse_enabled = false
            tls_client_ca = "/pki/clients-ca.pem"
            tls_client_auth_dimse = "required"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("requires TLS to be enabled"), "{err}");
    }

    /// A real certificate and key on disk. The material checks read what a
    /// listener would, so a fictional path no longer stands in for one.
    fn tls_material(dir: &Path) -> (PathBuf, PathBuf) {
        let signing_key = rcgen::KeyPair::generate().expect("a key");
        let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
            .expect("parameters")
            .self_signed(&signing_key)
            .expect("a certificate");
        let cert_path = dir.join("server.pem");
        let key_path = dir.join("server.key");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
        (cert_path, key_path)
    }

    #[test]
    fn client_auth_fully_configured_validates_ok() {
        let dir = tempfile::tempdir().unwrap();
        let (cert, key) = tls_material(dir.path());
        let cfg = parse(&format!(
            r#"
            [frontend]
            tls_cert = '{cert}'
            tls_key = '{key}'
            tls_client_ca = '{cert}'
            tls_client_auth_dimse = "required"
            tls_client_auth_dicomweb = "optional"
            [archive]
            dir = "/tmp/dicom"
            "#,
            cert = cert.display(),
            key = key.display(),
        ));
        assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
    }

    /// The certificate path with a typo in it: fatal at the listener, so it
    /// has to be fatal here, where it can still be corrected.
    #[test]
    fn an_unreadable_frontend_certificate_is_refused() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dimse"
            tls_cert = "/nonexistent/server.pem"
            tls_key = "/nonexistent/server.key"
            tls_dimse_enabled = true
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("tls_cert"), "{err}");
        assert!(err.contains("cannot read"), "{err}");
    }

    #[test]
    fn a_certificate_that_is_not_certificate_pem_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (_, key) = tls_material(dir.path());
        // The classic slip: cert and key the right way round in the editor,
        // the wrong way round in the file.
        let cfg = parse(&format!(
            r#"
            [frontend]
            mode = "dimse"
            tls_cert = '{key}'
            tls_key = '{key}'
            tls_dimse_enabled = true
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
            key = key.display(),
        ));
        let err = validate(&cfg).unwrap_err().to_string();
        assert!(err.contains("holds no certificates"), "{err}");
    }

    /// Material for a listener this instance does not run is not its problem.
    #[test]
    fn an_unused_certificate_path_is_not_checked() {
        let cfg = parse(
            r#"
            [frontend]
            mode = "dimse"
            tls_cert = "/nonexistent/server.pem"
            tls_key = "/nonexistent/server.key"
            tls_dimse_enabled = false
            [backend]
            mode = "archive"
            [archive]
            dir = "/tmp/dicom"
            "#,
        );
        assert!(validate(&cfg).is_ok(), "{:?}", validate(&cfg));
    }

    // ── SCP defaults ──────────────────────────────────────────────────────────

    #[test]
    fn scp_config_defaults_match_spec() {
        let scp = ScpConfig::default();
        assert_eq!(scp.ae_title, "DICOM-GATEWAY");
        assert_eq!(scp.host, "0.0.0.0");
        assert_eq!(scp.port, 11112);
        assert_eq!(scp.max_pdu_length, 262_144);
        assert_eq!(scp.max_associations, 10);
    }
}
