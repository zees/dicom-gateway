/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime},
};

// ── DIMSE SCP per-association state ───────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum ScpOp {
    Idle,
    CFind,
    CGet,
    CMove,
    CStore,
    CEcho,
}

impl ScpOp {
    pub fn label(&self) -> &'static str {
        match self {
            ScpOp::Idle   => "—",
            ScpOp::CFind  => "C-FIND",
            ScpOp::CGet   => "C-GET",
            ScpOp::CMove  => "C-MOVE",
            ScpOp::CStore => "C-STORE",
            ScpOp::CEcho  => "C-ECHO",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScpAssocEntry {
    pub id:        u64,
    pub peer_addr: String,
    pub peer_aet:  String,
    pub op:        ScpOp,
    pub started:   Instant,
}

// ── Transfer history entries ──────────────────────────────────────────────────

/// A single DICOM instance that passed through the broker.
#[derive(Clone, Debug)]
pub struct TransferEntry {
    pub seq:                 u64,
    pub sop_instance_uid:    String,
    pub study_instance_uid:  String,
    pub series_instance_uid: String,
    pub sop_class_uid:       String,
    /// Source AET (incoming) or destination AET (outgoing). Empty for HTTP peers.
    pub peer_aet:            String,
    /// Source address (incoming) or destination address (outgoing).
    pub peer_addr:           String,
    /// True for incoming, false for outgoing — controls dialog labels.
    pub incoming:            bool,
    pub time:                SystemTime,
}

// ── Log ring buffer ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

pub struct LogLine {
    pub level:   LogLevel,
    pub message: String,
    pub time:    SystemTime,
}

#[derive(Clone, Debug)]
pub struct FrontendTlsCertInfo {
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

// ── Static config info for display ───────────────────────────────────────────

/// Describes which components are configured, for display in the TUI.
pub struct BrokerConfig {
    /// e.g. "config.toml"
    pub config_name: String,
    /// e.g. "0.0.0.0:11112 (BROKER)"
    pub dimse_scp: Option<String>,
    /// e.g. "0.0.0.0:8080"
    pub dicomweb_frontend: Option<String>,
    /// e.g. "/dicomweb"
    pub dicomweb_frontend_path: Option<String>,
    /// True when the DIMSE SCP is configured to use TLS.
    pub dimse_tls: bool,
    /// True when the DICOMWeb HTTP frontend is configured to use TLS.
    pub dicomweb_tls: bool,
    /// Parsed X.509 details for the shared frontend TLS certificate.
    pub frontend_tls_cert: Option<FrontendTlsCertInfo>,
    /// e.g. "pacs.example.com:104 / AET PACS / max 4"
    pub dimse_scu: Option<String>,
    /// e.g. "https://dicomweb.example.com/wado"
    pub dicomweb_backend: Option<String>,
    /// e.g. "/var/lib/dicom-broker/archive"
    pub archive: Option<String>,
    /// e.g. "2 destinations" or "https://cloud.example.org/stow"
    pub send_rs: Option<String>,
    /// True when `[auth]` is configured (JWT authentication enforced).
    pub auth_enabled: bool,
}

// ── Central observable state ──────────────────────────────────────────────────

pub struct BrokerState {
    pub cfg:               BrokerConfig,
    pub scp_assocs:        Mutex<Vec<ScpAssocEntry>>,
    pub http_active:       AtomicU32,
    pub scu_active:        AtomicU32,
    pub dw_backend_active: AtomicU32,
    pub archive_active:    AtomicU32,
    pub send_rs_active:    AtomicU32,
    pub logs:              Mutex<VecDeque<LogLine>>,
    pub incoming:          Mutex<VecDeque<TransferEntry>>,
    pub outgoing:          Mutex<VecDeque<TransferEntry>>,
    pub next_id:           AtomicU64,
}

impl BrokerState {
    pub fn new(cfg: BrokerConfig) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            scp_assocs:        Mutex::new(Vec::new()),
            http_active:       AtomicU32::new(0),
            scu_active:        AtomicU32::new(0),
            dw_backend_active: AtomicU32::new(0),
            archive_active:    AtomicU32::new(0),
            send_rs_active:    AtomicU32::new(0),
            logs:              Mutex::new(VecDeque::with_capacity(1000)),
            incoming:          Mutex::new(VecDeque::new()),
            outgoing:          Mutex::new(VecDeque::new()),
            next_id:           AtomicU64::new(1),
        })
    }

    pub fn push_log(&self, level: LogLevel, message: String) {
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if logs.len() >= 1000 {
            logs.pop_front();
        }
        logs.push_back(LogLine { level, message, time: SystemTime::now() });
    }

    pub fn push_incoming(&self, entry: TransferEntry) {
        let mut q = self.incoming.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= 200 {
            q.pop_front();
        }
        q.push_back(entry);
    }

    pub fn push_outgoing(&self, entry: TransferEntry) {
        let mut q = self.outgoing.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= 200 {
            q.pop_front();
        }
        q.push_back(entry);
    }

    pub fn next_seq(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Register a new inbound DIMSE association. The returned guard removes the
    /// entry from the list when dropped.
    pub fn register_scp_assoc(self: &Arc<Self>, peer_addr: String) -> ScpAssocGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.scp_assocs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ScpAssocEntry {
                id,
                peer_addr,
                peer_aet: String::new(),
                op: ScpOp::Idle,
                started: Instant::now(),
            });
        ScpAssocGuard { state: Arc::clone(self), id }
    }

    pub fn inc_http(&self) { self.http_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_http(&self) { self.http_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_scu(&self)  { self.scu_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_scu(&self)  { self.scu_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_dw_backend(&self) { self.dw_backend_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_dw_backend(&self) { self.dw_backend_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_archive(&self) { self.archive_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_archive(&self) { self.archive_active.fetch_sub(1, Ordering::Relaxed); }

    pub fn inc_send_rs(&self) { self.send_rs_active.fetch_add(1, Ordering::Relaxed); }
    pub fn dec_send_rs(&self) { self.send_rs_active.fetch_sub(1, Ordering::Relaxed); }
}

// ── RAII guard for a single SCP association ───────────────────────────────────

pub struct ScpAssocGuard {
    state: Arc<BrokerState>,
    pub id: u64,
}

impl ScpAssocGuard {
    pub fn broker_state(&self) -> &Arc<BrokerState> {
        &self.state
    }

    /// Returns `(peer_addr, peer_aet)` for the association this guard tracks.
    pub fn peer_info(&self) -> (String, String) {
        if let Ok(g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter().find(|e| e.id == self.id) {
                return (e.peer_addr.clone(), e.peer_aet.clone());
            }
        (String::new(), String::new())
    }

    pub fn set_aet(&self, aet: impl Into<String>) {
        if let Ok(mut g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter_mut().find(|e| e.id == self.id) {
                e.peer_aet = aet.into();
            }
    }

    pub fn set_op(&self, op: ScpOp) {
        if let Ok(mut g) = self.state.scp_assocs.lock()
            && let Some(e) = g.iter_mut().find(|e| e.id == self.id) {
                e.op = op;
            }
    }
}

impl Drop for ScpAssocGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.scp_assocs.lock() {
            g.retain(|e| e.id != self.id);
        }
    }
}
