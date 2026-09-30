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
//! Bytes on disk of the studies, series or instances the tree lists.
//!
//! Not part of the QIDO-RS answers the tree is built from: those go through
//! the frontend's code, and a size on disk is not a DICOM attribute.

use std::collections::HashMap;

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::archive::ScopeColumn;

use super::BrowserState;

/// Most UIDs one request may name: a search lists at most two pages of
/// [`MAX_RESULTS`](super::MAX_RESULTS) studies.
const MAX_UIDS: usize = 2 * super::MAX_RESULTS;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Level {
    Study,
    Series,
    Instance,
}

#[derive(Debug, Deserialize)]
pub(super) struct SizesRequest {
    level: Level,
    uids: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SizesAnswer {
    /// Bytes per UID; a UID no longer in the archive is left out.
    sizes: HashMap<String, u64>,
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// `POST /api/sizes` — a POST only because a search's UIDs do not fit a URL.
pub(super) async fn post_sizes(
    State(state): State<BrowserState>,
    headers: HeaderMap,
    Json(req): Json<SizesRequest>,
) -> Response {
    if !super::same_origin(&headers) {
        return refuse(StatusCode::FORBIDDEN, "foreign origin");
    }
    if req.uids.len() > MAX_UIDS {
        return refuse(StatusCode::BAD_REQUEST, format!("at most {MAX_UIDS} UIDs at once"));
    }
    let Some(store) = state.gateway.archive_store.get().cloned() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "the archive is not open yet");
    };
    let scope = match req.level {
        Level::Study => ScopeColumn::Study,
        Level::Series => ScopeColumn::Series,
        Level::Instance => ScopeColumn::Instance,
    };
    let uids: Vec<String> = req.uids.iter().map(|u| u.trim().to_string()).filter(|u| !u.is_empty()).collect();

    match tokio::task::spawn_blocking(move || store.file_sizes(scope, &uids)).await {
        Ok(Ok(sizes)) => Json(SizesAnswer { sizes }).into_response(),
        Ok(Err(e)) => {
            warn!(error = %format!("{e:#}"), "Archive browser: size query failed");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
        }
        Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}
