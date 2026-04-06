//! Shared state for the DICOMWeb HTTP frontend, injected into every axum handler.

use std::sync::Arc;

use crate::backend::Backend;

/// Per-request-accessible state for the DICOMWeb server frontend.
#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<Backend>,
}

impl AppState {
    pub fn new(backend: Backend) -> Self {
        Self {
            backend: Arc::new(backend),
        }
    }
}
