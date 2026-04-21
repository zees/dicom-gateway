//! Shared state for the DICOMWeb HTTP frontend, injected into every axum handler.

use std::sync::Arc;

use crate::{backend::Backend, tui::BrokerState};

/// Per-request-accessible state for the DICOMWeb server frontend.
#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<Backend>,
    pub broker:  Arc<BrokerState>,
}

impl AppState {
    pub fn new(backend: Backend, broker: Arc<BrokerState>) -> Self {
        Self {
            backend: Arc::new(backend),
            broker,
        }
    }
}
