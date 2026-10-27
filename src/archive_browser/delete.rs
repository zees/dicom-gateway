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
//! Deleting from the archive browser: studies, series or instances — a
//! patient is its studies.
//!
//! The same removal as the non-standard DICOMweb DELETE, through
//! `Backend::delete`, so the change feed records it the same way, and governed
//! by the same `[archive] allow_delete`.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use tracing::{error, info};

use std::sync::Arc;

use crate::audit::{context::archived_study, DataAction, Outcome};
use crate::backend::{Backend, BackendTrait};

use super::{send::ScopeItem, BrowserState};

/// Most scopes one delete may name.
const MAX_ITEMS: usize = 1000;

#[derive(Debug, Deserialize)]
pub(super) struct DeleteRequest {
    items: Vec<ScopeItem>,
}

fn refuse(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// `POST /api/delete` — remove every scope; answers the instances removed and
/// the scopes that were already gone.
pub(super) async fn post_delete(
    State(state): State<BrowserState>,
    headers: HeaderMap,
    Json(req): Json<DeleteRequest>,
) -> Response {
    if !super::same_origin(&headers) {
        return refuse(StatusCode::FORBIDDEN, "foreign origin");
    }
    if !state.allow_delete {
        return refuse(StatusCode::METHOD_NOT_ALLOWED, "deleting is switched off: [archive] allow_delete = false");
    }
    if req.items.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "nothing selected to delete");
    }
    if req.items.len() > MAX_ITEMS {
        return refuse(StatusCode::BAD_REQUEST, format!("at most {MAX_ITEMS} entries can be deleted at once"));
    }
    let mut scopes = Vec::with_capacity(req.items.len());
    for item in &req.items {
        match item.instance_id() {
            Ok(id) => scopes.push((item, id)),
            Err(e) => return refuse(StatusCode::BAD_REQUEST, e.to_string()),
        }
    }
    let Some(backend) = state.backend() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "the archive is not open yet");
    };

    let mut deleted = 0usize;
    let mut not_found = Vec::new();
    let audit = state.gateway.audit().cloned();
    for (item, id) in scopes {
        // Named before it goes: afterwards the index no longer knows the patient.
        let study = match (&audit, &backend) {
            (Some(_), Backend::LocalArchive(store)) => {
                let (store, uid) = (Arc::clone(store), id.study_uid().to_string());
                tokio::task::spawn_blocking(move || archived_study(&store, &uid)).await.ok()
            }
            _ => None,
        };
        let record = |outcome| {
            if let (Some(audit), Some(study)) = (&audit, &study) {
                audit.accessed(super::browser_actor(), DataAction::Delete, outcome, vec![study.clone()]);
            }
        };
        match backend.delete(&id, None).await {
            Ok(Some(0)) | Ok(None) => not_found.push(item.describe()),
            Ok(Some(n)) => {
                deleted += n;
                record(Outcome::Success);
            }
            Err(e) => {
                record(Outcome::SeriousFailure);
                error!(error = %format!("{e:#}"), scope = %item.describe(), "Archive browser: delete failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({
                        "error": format!("deleting {} failed: {e:#}", item.describe()),
                        "deleted": deleted,
                        "not_found": not_found,
                    })),
                )
                    .into_response();
            }
        }
    }

    info!(deleted, not_found = not_found.len(), "Archive browser: instances deleted");
    Json(serde_json::json!({ "deleted": deleted, "not_found": not_found })).into_response()
}
