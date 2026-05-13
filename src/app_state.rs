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
//! Shared state for the DICOMWeb HTTP frontend, injected into every axum handler.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;

use crate::{backend::{Backend, SendResult, SendStatus}, config::AuthConfig, tui::BrokerState};

/// State of one active or recently completed SEND-RS transaction.
pub struct SendState {
    pub result:     SendResult,
    pub created_at: Instant,
    /// True once the background task has written a terminal status.
    pub finished:   bool,
}

/// Per-request-accessible state for the DICOMWeb server frontend.
#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<Backend>,
    pub broker:  Arc<BrokerState>,
    /// Present when `[auth]` is configured; `None` means auth is disabled.
    pub auth: Option<Arc<AuthConfig>>,
    /// In-flight and recently completed SEND-RS transactions, keyed by transaction UID.
    pub send_requests: Arc<RwLock<HashMap<String, SendState>>>,
    /// How long to keep a completed transaction visible for polling (seconds).
    pub send_request_ttl_secs: u64,
    /// Full URL of the DICOMweb endpoint to embed in FHIR ImagingStudy.endpoint.
    /// Set when `[frontend.fhir]` is configured alongside the archive backend.
    pub fhir_dicomweb_endpoint: Option<String>,
}

impl AppState {
    pub fn new(
        backend: Backend,
        broker: Arc<BrokerState>,
        auth: Option<AuthConfig>,
        send_request_ttl_secs: u64,
    ) -> Self {
        Self {
            backend: Arc::new(backend),
            broker,
            auth: auth.map(Arc::new),
            send_requests: Arc::new(RwLock::new(HashMap::new())),
            send_request_ttl_secs,
            fhir_dicomweb_endpoint: None,
        }
    }

    pub fn with_fhir_endpoint(mut self, url: Option<String>) -> Self {
        self.fhir_dicomweb_endpoint = url;
        self
    }

    /// Insert a new transaction as Pending with `remaining` set to the instance count.
    pub async fn register_send(&self, tx_uid: String, remaining: u16) {
        let result = SendResult { remaining, ..Default::default() };
        self.send_requests.write().await.insert(tx_uid, SendState {
            result,
            created_at: Instant::now(),
            finished: false,
        });
    }

    /// Update counters for a running transaction; mark finished when terminal.
    pub async fn update_send(&self, tx_uid: &str, result: SendResult) {
        let finished = result.status != SendStatus::Pending;
        if let Some(entry) = self.send_requests.write().await.get_mut(tx_uid) {
            entry.result   = result;
            entry.finished = finished;
        }
    }

    /// Spawn a background task that evicts completed, TTL-expired transactions every 60 s.
    /// Uses a weak reference so the task stops automatically when the server shuts down.
    pub fn start_cleanup_task(state: &Arc<Self>) {
        let weak = Arc::downgrade(state);
        let ttl  = state.send_request_ttl_secs;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.tick().await; // skip the immediate first tick
            loop {
                interval.tick().await;
                match weak.upgrade() {
                    None => break,
                    Some(s) => {
                        s.send_requests.write().await.retain(|_, entry| {
                            !(entry.finished && entry.created_at.elapsed().as_secs() >= ttl)
                        });
                    }
                }
            }
        });
    }
}
