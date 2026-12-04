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
//!
//! A delete names many entries (plan 46). It keeps going past an entry that
//! fails, so the page learns exactly what is gone, and answers each entry's
//! outcome by its position in the request.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use std::sync::Arc;

use crate::audit::{context::archived_study, context::AuditContext, DataAction, Outcome};
use crate::backend::{Backend, BackendTrait, InstanceId};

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

/// What happened to one requested entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum EntryOutcome {
    Deleted,
    NotFound,
    Failed,
}

#[derive(Debug, Serialize)]
struct EntryResult {
    /// Position of the entry in the request's `items`.
    index: usize,
    outcome: EntryOutcome,
    /// Instances removed.
    instances: usize,
}

#[derive(Debug, Serialize)]
struct Failure {
    scope: String,
    error: String,
}

/// The answer to one delete.
#[derive(Debug, Serialize)]
struct DeleteReport {
    /// Instances removed in all.
    deleted: usize,
    /// Entries that were already gone.
    not_found: Vec<String>,
    /// Entries whose removal failed; the others were still removed.
    failed: Vec<Failure>,
    results: Vec<EntryResult>,
}

/// Removes one scope: `Ok(None)` or `Ok(Some(0))` when it was already gone.
trait Remover {
    async fn remove(&self, id: &InstanceId) -> anyhow::Result<Option<usize>>;
}

/// The archive's removal, with one DICOM Instances Accessed (Delete) record
/// per entry (plan 43).
struct ArchiveRemover {
    backend: Backend,
    audit: Option<Arc<AuditContext>>,
}

impl Remover for ArchiveRemover {
    async fn remove(&self, id: &InstanceId) -> anyhow::Result<Option<usize>> {
        // Named before it goes: afterwards the index no longer knows the patient.
        let study = match (&self.audit, &self.backend) {
            (Some(_), Backend::LocalArchive(store)) => {
                let (store, uid) = (Arc::clone(store), id.study_uid().to_string());
                tokio::task::spawn_blocking(move || archived_study(&store, &uid)).await.ok()
            }
            _ => None,
        };
        let result = self.backend.delete(id, None).await;
        let outcome = match &result {
            Ok(Some(n)) if *n > 0 => Some(Outcome::Success),
            Ok(_) => None,
            Err(_) => Some(Outcome::SeriousFailure),
        };
        if let (Some(audit), Some(study), Some(outcome)) = (&self.audit, study, outcome) {
            audit.accessed(super::browser_actor(), DataAction::Delete, outcome, vec![study]);
        }
        result
    }
}

/// Remove every scope in turn; a failure is reported and the next one tried.
async fn delete_all(remover: &impl Remover, scopes: &[(&ScopeItem, InstanceId)]) -> DeleteReport {
    let mut report = DeleteReport { deleted: 0, not_found: Vec::new(), failed: Vec::new(), results: Vec::new() };
    for (index, (item, id)) in scopes.iter().enumerate() {
        let (outcome, instances) = match remover.remove(id).await {
            Ok(Some(0)) | Ok(None) => {
                report.not_found.push(item.describe());
                (EntryOutcome::NotFound, 0)
            }
            Ok(Some(n)) => {
                report.deleted += n;
                (EntryOutcome::Deleted, n)
            }
            Err(e) => {
                let e = format!("{e:#}");
                error!(error = %e, scope = %item.describe(), "Archive browser: delete failed");
                report.failed.push(Failure { scope: item.describe(), error: e });
                (EntryOutcome::Failed, 0)
            }
        };
        report.results.push(EntryResult { index, outcome, instances });
    }
    report
}

/// `POST /api/delete` — remove every scope; answers the instances removed,
/// the scopes that were already gone or failed, and each entry's outcome.
/// `500` only when every entry failed, with the same body.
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

    let remover = ArchiveRemover { backend, audit: state.gateway.audit().cloned() };
    let report = delete_all(&remover, &scopes).await;
    info!(
        deleted = report.deleted,
        not_found = report.not_found.len(),
        failed = report.failed.len(),
        "Archive browser: instances deleted"
    );
    report_response(report, scopes.len())
}

fn report_response(report: DeleteReport, entries: usize) -> Response {
    if report.failed.len() == entries {
        let mut body = serde_json::to_value(&report).unwrap_or_default();
        let error = match report.failed.as_slice() {
            [one] => format!("deleting {} failed: {}", one.scope, one.error),
            _ => format!("every entry failed; the first: {} — {}", report.failed[0].scope, report.failed[0].error),
        };
        body["error"] = serde_json::Value::String(error);
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
    }
    Json(report).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    /// Studies by UID with their instance counts; a UID mapped to `None` fails.
    struct Stub(Mutex<HashMap<String, Option<usize>>>);

    impl Stub {
        fn new(studies: &[(&str, Option<usize>)]) -> Self {
            Self(Mutex::new(studies.iter().map(|(uid, n)| (uid.to_string(), *n)).collect()))
        }
    }

    impl Remover for Stub {
        async fn remove(&self, id: &InstanceId) -> anyhow::Result<Option<usize>> {
            let mut studies = self.0.lock().unwrap();
            match studies.get(id.study_uid()).copied() {
                None => Ok(Some(0)),
                Some(None) => anyhow::bail!("permission denied"),
                Some(Some(n)) => {
                    studies.remove(id.study_uid());
                    Ok(Some(n))
                }
            }
        }
    }

    fn study(uid: &str) -> ScopeItem {
        serde_json::from_value(serde_json::json!({ "study": uid })).unwrap()
    }

    async fn run(stub: &Stub, items: &[ScopeItem]) -> DeleteReport {
        let scopes: Vec<_> = items.iter().map(|i| (i, i.instance_id().unwrap())).collect();
        delete_all(stub, &scopes).await
    }

    #[tokio::test]
    async fn an_entry_already_gone_is_reported_not_found() {
        let stub = Stub::new(&[("1.1", Some(3))]);
        let report = run(&stub, &[study("1.1"), study("2.2")]).await;
        assert_eq!(report.deleted, 3);
        assert_eq!(report.not_found, vec!["study 2.2".to_string()]);
        assert!(report.failed.is_empty());
        let outcomes: Vec<_> = report.results.iter().map(|r| (r.index, r.outcome, r.instances)).collect();
        assert_eq!(outcomes, vec![(0, EntryOutcome::Deleted, 3), (1, EntryOutcome::NotFound, 0)]);
    }

    #[tokio::test]
    async fn a_failing_entry_does_not_stop_the_others() {
        let stub = Stub::new(&[("1.1", Some(2)), ("2.2", None), ("3.3", Some(5))]);
        let report = run(&stub, &[study("1.1"), study("2.2"), study("3.3")]).await;
        assert_eq!(report.deleted, 7);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].scope, "study 2.2");
        let outcomes: Vec<_> = report.results.iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, vec![EntryOutcome::Deleted, EntryOutcome::Failed, EntryOutcome::Deleted]);
        assert_eq!(report_response(report, 3).status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn only_a_delete_where_everything_failed_is_an_error() {
        let stub = Stub::new(&[("1.1", None), ("2.2", None)]);
        let report = run(&stub, &[study("1.1"), study("2.2")]).await;
        assert_eq!(report.failed.len(), 2);
        assert_eq!(report_response(report, 2).status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
