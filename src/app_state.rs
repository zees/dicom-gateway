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
//! Shared state for the DICOMWeb HTTP frontend, injected into every axum handler.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;

use crate::{
    backend::{Backend, SendResult, SendStatus},
    config::{AuthConfig, DicomWebService, FrontendEncoding},
    tui::GatewayState,
};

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
    pub gateway:  Arc<GatewayState>,
    /// Present when `[auth]` is configured; `None` means auth is disabled.
    pub auth: Option<Arc<AuthConfig>>,
    /// True only for the local archive backend, where the frontend is the access
    /// control authority. In gateway mode a presented credential is relayed to the
    /// backend unchecked — the backend target decides whether to trust it.
    pub enforce_auth: bool,
    /// In-flight and recently completed SEND-RS transactions, keyed by transaction UID.
    pub send_requests: Arc<RwLock<HashMap<String, SendState>>>,
    /// How long to keep a completed transaction visible for polling (seconds).
    pub send_request_ttl_secs: u64,
    /// Full URL of the DICOMweb endpoint to embed in FHIR ImagingStudy.endpoint.
    /// Set when `[fhir]` mode = "local" is configured.
    pub fhir_dicomweb_endpoint: Option<String>,
    /// Whether the non-standard DICOMWeb DELETE extension is enabled. Only set
    /// for the archive backend (`[archive] allow_delete`); `false` → 405.
    pub allow_delete: bool,
    /// Whether the non-standard `{mount}/changes` feed is served. Only set for
    /// the archive backend (`[archive] changes`); `false` → the route is never
    /// registered, so the feed 404s.
    pub changes_enabled: bool,
    /// Services switched off in `[frontend.dicomweb] disabled_services`: their
    /// routes are not registered and neither OPTIONS nor the capabilities
    /// document mentions them.
    pub disabled_services: Vec<DicomWebService>,
    /// PS3.18 Annex H capabilities document, built once at startup because its
    /// content depends on the running configuration (see `changes_enabled` and
    /// `disabled_services`).
    /// Handlers clone the `Arc`, not the JSON.
    pub capabilities: Arc<serde_json::Value>,
    /// `[frontend.dicomweb] public_url`: the base of the `BulkDataURI`s
    /// `/metadata` sends. `None` builds them from the request.
    pub public_url: Option<String>,
    /// `[frontend.dicomweb] cors_allowed_origins`; empty sends no CORS headers.
    pub cors_allowed_origins: Vec<String>,
    /// `[frontend.dicomweb] encoding`: which of Part-10 and DICOM JSON the
    /// frontend serves and accepts.
    pub encoding: FrontendEncoding,
}

impl AppState {
    pub fn new(
        backend: Backend,
        gateway: Arc<GatewayState>,
        auth: Option<AuthConfig>,
        send_request_ttl_secs: u64,
    ) -> Self {
        let serves_metadata = backend.serves_metadata();
        Self {
            backend: Arc::new(backend),
            gateway,
            auth: auth.map(Arc::new),
            enforce_auth: true,
            send_requests: Arc::new(RwLock::new(HashMap::new())),
            send_request_ttl_secs,
            fhir_dicomweb_endpoint: None,
            allow_delete: false,
            changes_enabled: false,
            disabled_services: Vec::new(),
            capabilities: Arc::new(crate::dicomweb::server::http::handlers::build_capabilities(
                false, &[], FrontendEncoding::default(), serves_metadata,
            )),
            public_url: None,
            cors_allowed_origins: Vec::new(),
            encoding: FrontendEncoding::default(),
        }
    }

    pub fn service_enabled(&self, service: DicomWebService) -> bool {
        !self.disabled_services.contains(&service)
    }

    pub fn with_enforce_auth(mut self, enforce: bool) -> Self {
        self.enforce_auth = enforce;
        self
    }

    pub fn with_fhir_endpoint(mut self, url: Option<String>) -> Self {
        self.fhir_dicomweb_endpoint = url;
        self
    }

    pub fn with_public_url(mut self, url: Option<String>) -> Self {
        self.public_url = url.map(|u| u.trim().trim_end_matches('/').to_string()).filter(|u| !u.is_empty());
        self
    }

    pub fn with_cors_allowed_origins(mut self, origins: Vec<String>) -> Self {
        self.cors_allowed_origins = origins;
        self
    }

    /// Serve and accept only `encoding`; the capabilities document follows.
    pub fn with_encoding(mut self, encoding: FrontendEncoding) -> Self {
        self.encoding = encoding;
        self.rebuild_capabilities();
        self
    }

    pub fn with_allow_delete(mut self, allow: bool) -> Self {
        self.allow_delete = allow;
        self
    }

    /// Enable the `/changes` feed and advertise it in the capabilities
    /// document. Both are derived from this one call, so the route and the
    /// advertisement cannot drift apart.
    pub fn with_changes(mut self, enabled: bool) -> Self {
        self.changes_enabled = enabled;
        self.rebuild_capabilities();
        self
    }

    /// Switch services off, both their routes and their advertisement — the
    /// same one-call pairing as [`Self::with_changes`].
    pub fn with_disabled_services(mut self, disabled: Vec<DicomWebService>) -> Self {
        self.disabled_services = disabled;
        self.rebuild_capabilities();
        self
    }

    fn rebuild_capabilities(&mut self) {
        self.capabilities = Arc::new(crate::dicomweb::server::http::handlers::build_capabilities(
            self.changes_enabled,
            &self.disabled_services,
            self.encoding,
            self.backend.serves_metadata(),
        ));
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
