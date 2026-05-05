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

use std::sync::Arc;

use crate::{backend::Backend, config::AuthConfig, tui::BrokerState};

/// Per-request-accessible state for the DICOMWeb server frontend.
#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<Backend>,
    pub broker:  Arc<BrokerState>,
    /// Present when `[auth]` is configured; `None` means auth is disabled.
    pub auth: Option<Arc<AuthConfig>>,
}

impl AppState {
    pub fn new(backend: Backend, broker: Arc<BrokerState>, auth: Option<AuthConfig>) -> Self {
        Self {
            backend: Arc::new(backend),
            broker,
            auth: auth.map(Arc::new),
        }
    }
}
