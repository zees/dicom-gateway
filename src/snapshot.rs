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

/// An inbound association that has ended, listed for a few minutes after.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClosedScpAssocDto {
    pub id: u64,
    pub peer_addr: String,
    pub peer_aet: String,
    /// The last operation it carried; `idle` when it carried none.
    pub op: ScpOpDto,
    pub duration_ms: u64,
    /// How long ago it closed, in milliseconds — relative for the same reason
    /// as [`ScpAssocDto::age_ms`].
    pub closed_ago_ms: u64,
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
    /// The admin UI's SOP Classes tab shows learned classes and recoveries:
    /// a DIMSE backend retrieving by C-GET. Defaulted, so an older peer's
    /// hello still reads.
    #[serde(default)]
    pub sop_classes_learned: bool,
    /// It shows the DIMSE frontend's refused and not-offered classes.
    #[serde(default)]
    pub sop_classes_negotiation: bool,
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
    /// Filled only for the admin UI, newest first: the tray and the attach
    /// TUI poll every second and show open associations only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed_scp_assocs: Vec<ClosedScpAssocDto>,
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

// ── Performance report ────────────────────────────────────────────────────────
//
// Deliberately not a field of `Snapshot`: the tray and the attach TUI poll that
// every second and have no use for a thousand timing rows, so the admin UI
// fetches these separately and `PROTOCOL_VERSION` stays where it is.
//
// Durations are microseconds. Kinds and outcomes travel as their string ids so
// the enums stay in the gateway, next to the code that measures.

/// Response to the admin UI's `GET /api/perf`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfReportDto {
    /// Bumped on every reset; a client holding rows from another generation
    /// discards them.
    pub generation: u64,
    /// Start of the cumulative aggregates: process start or the last reset.
    pub since_unix_ms: u64,
    pub now_unix_ms: u64,
    /// Length of the `recent` aggregate window.
    pub window_secs: u64,
    /// Highest sequence numbers held, for the next request's cursors.
    pub op_seq: u64,
    pub assoc_seq: u64,
    /// Operations newer than the requested cursor, oldest first, of every
    /// client held.
    pub ops: Vec<OpRecordDto>,
    pub assocs: Vec<AssocRecordDto>,
    /// Per operation kind: of the clients the request named, or of every
    /// client when it named none.
    pub op_summary: Vec<OpSummaryDto>,
    /// Every client held, in no particular order.
    #[serde(default)]
    pub clients: Vec<PerfClientDto>,
    /// Operations kept per client: a client's oldest leave beyond it.
    #[serde(default)]
    pub ops_per_client: u64,
    /// Clients forgotten since `since_unix_ms` because too many were held.
    #[serde(default)]
    pub clients_dropped: u64,
    /// Inbound associations only.
    pub assoc_summary: AssocSummaryDto,
    /// The C-STORE associations the gateway opened to move destinations.
    pub out_assoc_summary: AssocSummaryDto,
    /// The DICOMweb backend's HTTP requests, one entry per request kind seen.
    #[serde(default)]
    pub request_summary: Vec<RequestSummaryDto>,
    /// Every operation kind, recorded or not — what the tab's menu offers.
    pub kinds: Vec<PerfKindDto>,
    /// The backend's WADO-RS retrieve cache (DIMSE, or DICOMweb in binary), when it has one.
    #[serde(default)]
    pub retrieve_cache: Option<RetrieveCacheDto>,
}

/// The backend's retrieve cache now: what it holds and how often it
/// answered. Hits and misses count requests, not instances.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RetrieveCacheDto {
    pub instances: usize,
    pub bytes: u64,
    pub max_bytes: u64,
    pub hits: u64,
    pub misses: u64,
}

/// One recordable operation kind and whether it is currently recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfKindDto {
    pub kind: String,
    pub label: String,
    pub protocol: String,
    pub recorded: bool,
    /// Switched off by `[performance] exclude` when the instance started.
    /// With `recorded` true, the tab has switched it back on until restart.
    pub excluded_in_config: bool,
}

/// One requester as the Performance tab tells them apart: a DIMSE calling AE
/// title, an HTTP client's IP address, or a SEND-RS destination.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerfClientDto {
    /// `ae:<AE title>`, `ip:<address>` or `dest:<host>`; what
    /// `OpRecordDto::client` and the `clients` query parameter name.
    pub id: String,
    pub label: String,
    /// `ae`, `ip` or `destination`.
    pub role: String,
    /// Frontends it used: `dimse`, `dicomweb`, `fhir`.
    pub protocols: Vec<String>,
    /// For an AE title, the addresses its associations came from, most
    /// recent last.
    pub addrs: Vec<String>,
    pub last_unix_ms: u64,
    /// Operations held for it.
    pub held: u64,
    /// Over all its operation kinds.
    pub recent: OpStatsDto,
    pub total: OpStatsDto,
}

/// One finished operation: request start to last response byte.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpRecordDto {
    pub seq: u64,
    /// The `PerfClientDto::id` it belongs to.
    #[serde(default)]
    pub client: String,
    /// e.g. `c_find`, `wado_study`.
    pub kind: String,
    /// e.g. `C-FIND`, `WADO-RS study`.
    pub label: String,
    /// `dimse`, `dicomweb` or `fhir`.
    pub protocol: String,
    /// Backend that served it: `archive`, `dicomweb` or `dimse`.
    pub via: String,
    pub peer: String,
    pub assoc_id: Option<u64>,
    /// When the request started arriving.
    pub unix_ms: u64,
    pub total_us: u64,
    pub receive_us: u64,
    pub backend_us: u64,
    pub delivery_us: u64,
    /// Pipeline script hooks (`on_receive`, `on_stored`), when a pipeline ran
    /// for the operation.
    #[serde(default)]
    pub script_us: Option<u64>,
    /// `total − receive − backend − delivery − script`, clamped at zero.
    pub gateway_us: u64,
    pub first_us: Option<u64>,
    pub instances: u64,
    pub bytes: u64,
    /// `success`, `warning`, `failure` or `aborted`.
    pub outcome: String,
    /// Final DIMSE or HTTP status.
    pub status: Option<u16>,
    /// The study the request named, when it named one.
    pub study_uid: Option<String>,
    pub series_uid: Option<String>,
    /// The one instance involved: the one the request named, or the only one
    /// it moved. Absent when several were.
    pub sop_instance_uid: Option<String>,
    /// Distinct SOP classes received or delivered, in the order first seen.
    pub sop_classes: Vec<SopClassCountDto>,
    /// How the local archive spent its part of `backend_us`; absent for other
    /// backends and for archive calls that do no timed work.
    pub archive: Option<ArchivePhasesDto>,
    /// How the DICOMweb backend spent its part of `backend_us`; absent for
    /// other backends.
    #[serde(default)]
    pub dicomweb: Option<DicomWebPhasesDto>,
    /// How the DIMSE backend spent its part of `backend_us`; absent for other
    /// backends.
    #[serde(default)]
    pub dimse: Option<DimsePhasesDto>,
    /// Backend request rows held for `GET /api/perf/ops/{seq}/requests`; 0
    /// when there are none or they were evicted.
    #[serde(default)]
    pub request_rows: u32,
    /// The rows were dropped to keep memory bounded; phases and counters stay.
    #[serde(default)]
    pub rows_evicted: bool,
}

/// The DICOMweb backend's timing of one operation.
///
/// Each phase is the wall time during which at least one of the operation's
/// requests was in it, so parallel downloads are not counted twice. Phases
/// overlap each other on the parallel path and can add up to more than the
/// backend wait.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DicomWebPhasesDto {
    /// Parallel downloads waiting for a connection from the retrieve pool.
    pub pool_us: u64,
    /// Request sent, waiting for the response headers.
    pub server_us: u64,
    /// STOW-RS bodies being sent.
    pub upload_us: u64,
    /// Waiting for response body bytes.
    pub download_us: u64,
    /// Parsing QIDO-RS JSON answers.
    pub decode_us: u64,
    /// Backing off after 503 / 429.
    pub retry_us: u64,
    /// A result ready, waiting for the operation's task to pick it up.
    pub resume_us: u64,
    pub requests: u64,
    pub retries: u64,
    /// Response body bytes.
    pub bytes_in: u64,
    /// STOW-RS body bytes.
    pub bytes_out: u64,
}

/// The DIMSE backend's timing of one operation.
///
/// Each phase is the wall time during which at least one of the operation's
/// associations was in it, so parallel retrieve associations are not counted
/// twice. Phases overlap each other on the parallel path and can add up to
/// more than the backend wait.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimsePhasesDto {
    /// Waiting for one of the backend's outbound-association slots.
    pub permit_us: u64,
    /// Connecting and negotiating, including the pauses before a retry of a
    /// transient A-ASSOCIATE-RJ.
    pub associate_us: u64,
    /// A request sent, waiting for the peer's first response to it.
    pub wait_us: u64,
    /// Awaiting further PDUs of a transfer: bandwidth from the peer. The wait
    /// for the operation to take an instance is delivery, not this.
    pub stream_us: u64,
    /// C-STORE datasets being written, each until its C-STORE-RSP.
    pub send_us: u64,
    /// A result ready, waiting for the operation's task to pick it up.
    pub resume_us: u64,
    /// Associations the backend opened for the operation.
    pub associations: u64,
    pub instances: u64,
    /// Dataset bytes received from the peer.
    pub bytes_in: u64,
    /// Dataset bytes sent to the peer.
    pub bytes_out: u64,
}

/// Mean DIMSE phases over the completed operations that carried them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DimseMeansDto {
    pub permit_us: u64,
    pub associate_us: u64,
    pub wait_us: u64,
    pub stream_us: u64,
    pub send_us: u64,
    pub resume_us: u64,
    pub associations: f64,
}

/// Mean DICOMweb phases over the completed operations that carried them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DicomWebMeansDto {
    pub pool_us: u64,
    pub server_us: u64,
    pub upload_us: u64,
    pub download_us: u64,
    pub decode_us: u64,
    pub retry_us: u64,
    pub resume_us: u64,
    pub requests: f64,
}

/// Per request kind of a relaying backend.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSummaryDto {
    /// `qido`, `wado`, `stow`, `echo`, or `c_find` / `c_get` / `c_move` /
    /// `c_store` / `c_echo` for the DIMSE backend.
    pub kind: String,
    /// e.g. `QIDO-RS`.
    pub label: String,
    pub recent: RequestStatsDto,
    pub total: RequestStatsDto,
}

/// Durations are measured from the request's first attempt, so a parallel
/// download's wait for a connection is not in them. They cover requests that
/// were answered and read to the end, whatever their status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestStatsDto {
    pub count: u64,
    /// No response, an error status, or a broken body.
    pub failed: u64,
    /// The body was not read to the end: the operation stopped reading.
    pub aborted: u64,
    /// Answered only after at least one retry.
    pub retried: u64,
    pub p50_headers_us: Option<u64>,
    pub p95_headers_us: Option<u64>,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub max_us: Option<u64>,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Summed time spent waiting for body bytes — the denominator for the
    /// download rate per request.
    pub download_us: u64,
}

/// Response to `GET /api/perf/ops/{seq}/requests`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpRequestsDto {
    /// Every request the operation made, whether a row was kept or not.
    pub requests: u64,
    /// Requests without a row: beyond the kept ones.
    pub rows_dropped: u64,
    pub rows_evicted: bool,
    /// Sorted by the time each was queued.
    pub rows: Vec<BackendRequestDto>,
}

/// One request to a relaying backend — one HTTP request to the DICOMweb
/// backend, one DIMSE operation on one association for the DIMSE backend.
/// Times are microseconds since the operation started.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendRequestDto {
    pub kind: String,
    pub label: String,
    pub method: String,
    /// Relative to the backend's base URL, with query values outside a short
    /// allow-list left out; for the DIMSE backend, the scope it named, as
    /// `study/<uid>`.
    pub path: String,
    /// HTTP status, or the DIMSE status word for a DIMSE kind.
    pub status: Option<u16>,
    /// Transport error or broken body, one line.
    pub error: Option<String>,
    /// `ok`, `failed` or `aborted`.
    pub outcome: String,
    pub retries: u32,
    pub queued_us: u64,
    /// First attempt sent (after any wait for a connection).
    pub sent_us: Option<u64>,
    /// STOW-RS: last body byte handed over.
    pub uploaded_us: Option<u64>,
    pub headers_us: Option<u64>,
    pub done_us: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
}

/// The local archive's own timing, measured inside its worker threads.
///
/// For a retrieve of several instances, files are read ahead while earlier
/// ones are still being delivered, so these can add up to more than the
/// backend wait.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchivePhasesDto {
    /// SQLite: a connection from the pool, then the query or insert.
    pub db_us: u64,
    /// Reading or writing the instance files.
    pub file_us: u64,
    /// Waiting for a worker thread to start the archive's task.
    pub queue_us: u64,
    /// The archive's result ready, waiting for the operation's task to be
    /// polled again and pick it up.
    pub resume_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SopClassCountDto {
    pub uid: String,
    /// Standard name, e.g. `RT Dose Storage`; empty for a private class.
    pub name: String,
    /// Instances of this class in the operation.
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpSummaryDto {
    pub kind: String,
    pub label: String,
    pub protocol: String,
    pub via: String,
    /// The last `window_secs`.
    pub recent: OpStatsDto,
    /// Since `since_unix_ms`.
    pub total: OpStatsDto,
}

/// Latency figures cover completed operations (success and warning) only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpStatsDto {
    pub ok: u64,
    pub warnings: u64,
    pub failed: u64,
    pub aborted: u64,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub p99_us: Option<u64>,
    pub max_us: Option<u64>,
    pub mean_us: Option<u64>,
    pub mean_receive_us: Option<u64>,
    pub mean_backend_us: Option<u64>,
    pub mean_delivery_us: Option<u64>,
    pub mean_gateway_us: Option<u64>,
    pub mean_first_us: Option<u64>,
    /// Means of the archive phases, over the operations that have them.
    pub mean_db_us: Option<u64>,
    pub mean_file_us: Option<u64>,
    pub mean_queue_us: Option<u64>,
    pub mean_resume_us: Option<u64>,
    /// Mean script time, over the operations a pipeline script ran for.
    #[serde(default)]
    pub mean_script_us: Option<u64>,
    /// Means of the DICOMweb phases, over the operations that have them.
    #[serde(default)]
    pub dicomweb: Option<DicomWebMeansDto>,
    /// Means of the DIMSE phases, over the operations that have them.
    #[serde(default)]
    pub dimse: Option<DimseMeansDto>,
    pub instances: u64,
    pub bytes: u64,
    /// Summed duration of the completed operations — the denominator for
    /// per-operation throughput.
    pub busy_us: u64,
}

/// One finished DIMSE association.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssocRecordDto {
    pub seq: u64,
    pub assoc_id: u64,
    /// `in` for an association a peer opened, `out` for one the gateway
    /// opened.
    pub direction: String,
    /// What an outbound association was for: `backend` for one the DIMSE
    /// backend opened to serve an operation, `destination` for a C-STORE
    /// association to a move or SEND-RS destination. Empty when inbound.
    #[serde(default)]
    pub purpose: String,
    /// The calling AE (inbound) or the called AE (outbound).
    pub peer_aet: String,
    pub peer_addr: String,
    /// TCP accept (inbound) or the first connect attempt (outbound).
    pub unix_ms: u64,
    pub total_us: u64,
    /// Until A-ASSOCIATE-AC was sent (inbound) or received (outbound);
    /// absent when negotiation never completed.
    pub setup_us: Option<u64>,
    /// Operations (inbound) or C-STOREs (outbound) carried.
    pub ops: u32,
    pub instances: u64,
    pub bytes: u64,
    /// `released`, `peer_aborted`, `aborted`, `idle_timeout`, `refused`,
    /// `limit_reached`, `negotiation_failed` or `peer_busy`.
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssocSummaryDto {
    pub recent: AssocStatsDto,
    pub total: AssocStatsDto,
}

/// Durations cover associations that were established and then ended —
/// refusals and failed negotiations are only counted, in `failed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssocStatsDto {
    pub released: u64,
    pub idle_timeout: u64,
    /// Aborted by either side.
    pub aborted: u64,
    pub failed: u64,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub max_us: Option<u64>,
    pub mean_us: Option<u64>,
    pub mean_setup_us: Option<u64>,
    pub mean_ops: Option<f64>,
    pub instances: u64,
    pub bytes: u64,
}

