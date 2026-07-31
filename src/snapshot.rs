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
//! Wire representation of a running gateway's observable state.
//!
//! The TUI renderer reads `&GatewayState` and nothing else, so an observer in
//! another process only has to rebuild that struct from a snapshot to get the
//! identical display — there is no second TUI definition to keep in step.
//!
//! These are plain data types with no dependency on the gateway internals, so
//! they live in the library: the tray application reads the same snapshots to
//! show live per-instance counters without linking the gateway.

use serde::{Deserialize, Serialize};


/// Wire format version.  Bumped whenever the payload changes shape; client and
/// service must agree exactly, because a partially-understood snapshot would
/// render a plausible but wrong picture of a live system.
pub const PROTOCOL_VERSION: u32 = 1;

// ── Enum mirrors ──────────────────────────────────────────────────────────────
//
// `ScpOp` and friends live in `state.rs` without serde derives; mirroring them
// keeps serialization concerns out of the hot in-process state.

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScpOpDto {
    Idle,
    CFind,
    CGet,
    CMove,
    CStore,
    CEcho,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevelDto {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferProtocolDto {
    Dimse,
    DicomWeb,
}

// ── Record mirrors ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScpAssocDto {
    pub id: u64,
    pub peer_addr: String,
    pub peer_aet: String,
    pub op: ScpOpDto,
    /// How long the association has been open, in milliseconds.
    ///
    /// `Instant` is a process-local monotonic reading and is meaningless in
    /// another process, so the age travels instead of the start point and the
    /// client re-anchors it against its own clock.
    pub age_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLineDto {
    pub seq: u64,
    pub level: LogLevelDto,
    pub message: String,
    pub unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferDto {
    pub seq: u64,
    pub sop_instance_uid: String,
    pub study_instance_uid: String,
    pub series_instance_uid: String,
    pub sop_class_uid: String,
    pub peer_aet: String,
    pub peer_addr: String,
    pub incoming: bool,
    pub protocol: TransferProtocolDto,
    pub unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsCertDto {
    pub cert_path: String,
    pub key_path: String,
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub serial: Option<String>,
    pub not_before: Option<String>,
    pub not_after: Option<String>,
    pub sans: Vec<String>,
    pub parse_error: Option<String>,
}

/// Static per-instance configuration.  Sent once, in the hello response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigDto {
    pub config_name: String,
    pub dimse_scp: Option<String>,
    pub dicomweb_frontend: Option<String>,
    pub dicomweb_frontend_path: Option<String>,
    pub fhir_frontend_path: Option<String>,
    pub fhir_remote_endpoint: Option<String>,
    pub dimse_tls: bool,
    pub dicomweb_tls: bool,
    pub frontend_tls_cert: Option<TlsCertDto>,
    pub dimse_scu: Option<String>,
    pub dicomweb_backend: Option<String>,
    pub archive: Option<String>,
    pub auth_enabled: bool,
}

// ── Snapshot ──────────────────────────────────────────────────────────────────

/// Response to `hello`: identity plus the static configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u32,
    pub pid: u32,
    pub version: String,
    /// Service start time, seconds since the unix epoch.
    pub started_unix: u64,
    pub instance: String,
    pub allow_control: bool,
    pub cfg: ConfigDto,
}

/// Response to `poll`: live counters plus everything newer than the sequence
/// numbers the client asked from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub scp_assocs: Vec<ScpAssocDto>,
    pub http_active: u32,
    pub scu_active: u32,
    pub dw_backend_active: u32,
    pub archive_active: u32,
    pub logs: Vec<LogLineDto>,
    pub incoming: Vec<TransferDto>,
    pub outgoing: Vec<TransferDto>,
    /// Highest sequence numbers held by the service, so a client that fell
    /// behind the ring buffer can tell it has a gap.
    pub log_seq: u64,
    pub xfer_seq: u64,
}

