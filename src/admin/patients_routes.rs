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
//! The Patients page (plan 32): listing the archive's patients, and
//! correcting, merging and moving them, with undo.
//!
//! The page is a static shell driven by `patients.js` over a JSON API. Reads
//! need only the admin session; every change also needs
//! `[archive] allow_patient_edit` and the session's CSRF header (checked by
//! the `require_session` middleware, like every other fetch post). An
//! operation runs as a background job; the page polls its progress.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::{
    extract::{Extension, Path, Query, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use tracing::{info, warn};

use crate::archive::{
    ArchiveStore, PatientOpBusy, PatientOpJob, PatientOpKind, PatientOpRequest, PatientValues,
};
use crate::audit::{
    context::{archived_study, AuditContext},
    Actor, DataAction, Outcome, PatientRef,
};
use crate::tui::state::SubscriptionEvent;

use super::auth::SessionInfo;
use super::server::{attr_escape, AdminState, ApiError};

/// History entries one request returns.
const HISTORY_LIMIT: usize = 100;
/// Most studies one operation may name.
const MAX_STUDIES: usize = 5000;

pub async fn get_patients_page(State(state): State<AdminState>, session: Option<Extension<SessionInfo>>) -> Html<String> {
    let (csrf, user) = match session.as_deref() {
        Some(s) => (s.csrf.clone(), s.user.clone()),
        None => (state.open_csrf.to_string(), String::new()),
    };
    let opts = &state.opts;
    Html(
        include_str!("assets/patients.html")
            .replace("{{csrf}}", &attr_escape(&csrf))
            .replace("{{user}}", &attr_escape(&user))
            .replace("{{name}}", &attr_escape(opts.title_name()))
            .replace("{{identity}}", &attr_escape(&opts.identity_label())),
    )
}

pub async fn patients_js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("assets/patients.js"),
    )
}

fn store(state: &AdminState) -> Result<Arc<ArchiveStore>, ApiError> {
    state
        .gateway
        .archive_store
        .get()
        .cloned()
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "this instance has no archive backend"))
}

fn internal(e: anyhow::Error) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

fn may_edit(state: &AdminState) -> Result<(), ApiError> {
    if state.opts.allow_patient_edit {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "patient editing is switched off: [archive] allow_patient_edit = false",
        ))
    }
}

fn who(session: Option<&SessionInfo>) -> String {
    session.map(|s| s.user.clone()).unwrap_or_else(|| "(no login configured)".to_string())
}

fn modifying_system(state: &AdminState) -> String {
    format!("DICOM Gateway {}", state.opts.title_name())
}

/// A refusal to start: busy is a conflict, anything else a bad request.
fn refused(e: anyhow::Error) -> ApiError {
    if e.downcast_ref::<PatientOpBusy>().is_some() {
        ApiError::new(StatusCode::CONFLICT, e.to_string())
    } else {
        ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    q: Option<String>,
}

pub async fn api_patients(
    State(state): State<AdminState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = store(&state)?;
    let patients = tokio::task::spawn_blocking(move || store.list_patients(query.q.as_deref()))
        .await
        .map_err(|e| internal(e.into()))?
        .map_err(internal)?;
    Ok(Json(serde_json::json!({
        "editable": state.opts.allow_patient_edit,
        "patients": patients,
    })))
}

#[derive(Debug, Deserialize)]
pub struct StudiesQuery {
    /// Patient ID; empty for instances without one.
    #[serde(default)]
    id: String,
}

pub async fn api_studies(
    State(state): State<AdminState>,
    Query(query): Query<StudiesQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = store(&state)?;
    let studies = tokio::task::spawn_blocking(move || store.patient_studies(&query.id))
        .await
        .map_err(|e| internal(e.into()))?
        .map_err(internal)?;
    Ok(Json(serde_json::json!({ "studies": studies })))
}

/// What an operation applies to: studies named directly, plus every study of
/// the patients named.
#[derive(Debug, Deserialize)]
pub struct Scope {
    #[serde(default)]
    studies: Vec<String>,
    #[serde(default)]
    patients: Vec<String>,
}

fn resolve(store: &ArchiveStore, scope: &Scope) -> anyhow::Result<Vec<String>> {
    let mut studies: BTreeSet<String> = scope.studies.iter().cloned().collect();
    for patient in &scope.patients {
        studies.extend(store.patient_studies(patient)?.into_iter().map(|s| s.study_instance_uid));
    }
    if studies.len() > MAX_STUDIES {
        anyhow::bail!("at most {MAX_STUDIES} studies can be changed at once");
    }
    Ok(studies.into_iter().collect())
}

pub async fn api_preview(
    State(state): State<AdminState>,
    Json(scope): Json<Scope>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = store(&state)?;
    let preview = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let studies = resolve(&store, &scope)?;
        store.preview_patient_op(&studies)
    })
    .await
    .map_err(|e| internal(e.into()))?
    .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    Ok(Json(serde_json::to_value(preview).unwrap_or_default()))
}

#[derive(Debug, Deserialize)]
pub struct StartRequest {
    kind: PatientOpKind,
    #[serde(flatten)]
    scope: Scope,
    values: PatientValues,
    #[serde(default = "default_true")]
    add_other_id: bool,
}

fn default_true() -> bool {
    true
}

pub async fn api_start(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    may_edit(&state)?;
    if req.kind == PatientOpKind::Undo {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "undo has its own endpoint"));
    }
    let store = store(&state)?;
    let user = who(session.as_deref());
    let system = modifying_system(&state);
    let job = tokio::task::spawn_blocking({
        let store = Arc::clone(&store);
        let user = user.clone();
        move || -> anyhow::Result<PatientOpJob> {
            let studies = resolve(&store, &req.scope)?;
            // What the history shows: who the studies belonged to, and to whom
            // they now belong.
            let preview = store.preview_patient_op(&studies)?;
            let from: BTreeSet<String> = preview.current.iter().map(|v| v.patient_id.clone()).collect();
            let names: BTreeSet<String> = preview.current.iter().map(|v| v.patient_name.clone()).collect();
            let summary = serde_json::json!({
                "from": from,
                "from_names": names,
                "to": req.values.patient_id,
                "to_name": req.values.patient_name,
                "studies": preview.studies,
            });
            store.begin_patient_op(PatientOpRequest {
                kind: req.kind,
                studies,
                values: req.values,
                add_other_id: req.add_other_id,
                summary,
                requested_by: user,
                modifying_system: system,
            })
        }
    })
    .await
    .map_err(|e| internal(e.into()))?
    .map_err(refused)?;
    Ok(Json(serde_json::json!({ "id": spawn_job(&state, job, &user) })))
}

pub async fn api_undo(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    may_edit(&state)?;
    let store = store(&state)?;
    let user = who(session.as_deref());
    let system = modifying_system(&state);
    let job = tokio::task::spawn_blocking({
        let user = user.clone();
        move || store.begin_undo(id, &user, &system)
    })
    .await
    .map_err(|e| internal(e.into()))?
    .map_err(refused)?;
    Ok(Json(serde_json::json!({ "id": spawn_job(&state, job, &user) })))
}

pub async fn api_resume(
    State(state): State<AdminState>,
    session: Option<Extension<SessionInfo>>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    may_edit(&state)?;
    let store = store(&state)?;
    let user = who(session.as_deref());
    let system = modifying_system(&state);
    let job = tokio::task::spawn_blocking(move || store.begin_resume(id, &system))
        .await
        .map_err(|e| internal(e.into()))?
        .map_err(refused)?;
    Ok(Json(serde_json::json!({ "id": spawn_job(&state, job, &user) })))
}

/// Record a finished patient operation (plan 43): Patient Record (update)
/// naming every patient it moved studies from and to, and DICOM Instances
/// Accessed (update) for the studies it changed, as they are now.
fn audit_patient_op(audit: &AuditContext, store: &ArchiveStore, op_id: i64, studies: &[String], user: &str) {
    let Ok(Some(op)) = store.patient_op(op_id) else { return };
    let outcome = match (op.state.as_str(), op.changed) {
        ("done", _) => Outcome::Success,
        ("failed", changed) if changed > 0 => Outcome::MinorFailure,
        _ => Outcome::SeriousFailure,
    };
    let actor = Actor::person(user, None);
    audit.patient_record(actor.clone(), DataAction::Update, outcome, patients_of(&op.summary));
    let changed = studies.iter().map(|uid| archived_study(store, uid)).collect();
    audit.accessed(actor, DataAction::Update, outcome, changed);
}

/// The patient IDs a history summary names: `from` and `to`, and for an
/// undo those of the operation it undid (`of`).
fn patients_of(summary: &serde_json::Value) -> Vec<PatientRef> {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for part in [summary, &summary["of"]] {
        if let Some(from) = part["from"].as_array() {
            ids.extend(from.iter().filter_map(|v| v.as_str()).map(str::to_string));
        }
        if let Some(to) = part["to"].as_str() {
            ids.insert(to.to_string());
        }
    }
    ids.into_iter()
        .filter(|id| !id.is_empty())
        .map(|id| PatientRef { id, issuer: None, name: None })
        .collect()
}

#[cfg(test)]
mod audit_tests {
    use super::patients_of;

    #[test]
    fn patients_come_from_the_summary_and_an_undone_ones() {
        let ids = |v: serde_json::Value| patients_of(&v).into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(serde_json::json!({"from": ["OLD", "OLD2"], "to": "NEW"})), ["NEW", "OLD", "OLD2"]);
        assert_eq!(ids(serde_json::json!({"undoes": 4, "of": {"from": ["A"], "to": "B"}})), ["A", "B"]);
        assert_eq!(ids(serde_json::json!({"from": [""], "to": null})), Vec::<String>::new());
    }
}

/// Run a started job in the background; once it is done, tell FHIR
/// subscribers which studies changed.
fn spawn_job(state: &AdminState, job: PatientOpJob, user: &str) -> i64 {
    let id = job.op_id();
    let gateway = Arc::clone(&state.gateway);
    let user = user.to_string();
    info!(op = id, user = %user, "Patient operation started from the admin UI");
    // A stop waits for it; one cut short can be resumed from the history.
    let running = gateway.shutdown.jobs.begin(format!("patient operation {id}"));
    tokio::spawn(async move {
        let _running = running;
        match tokio::task::spawn_blocking(move || job.run()).await {
            Ok(outcome) => {
                if let (Some(audit), Some(store)) = (gateway.audit().cloned(), gateway.archive_store.get().cloned()) {
                    let (studies, user) = (outcome.studies.clone(), user.clone());
                    let _ = tokio::task::spawn_blocking(move || audit_patient_op(&audit, &store, id, &studies, &user)).await;
                }
                for study in outcome.studies {
                    gateway.emit_subscription_event(SubscriptionEvent {
                        study_uid: study,
                        series_uid: String::new(),
                        sop_uid: String::new(),
                        patient_update: true,
                    });
                }
            }
            Err(e) => warn!(op = id, error = %e, "Patient operation task failed"),
        }
    });
    id
}

pub async fn api_op(State(state): State<AdminState>, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let store = store(&state)?;
    let op = tokio::task::spawn_blocking(move || store.patient_op(id))
        .await
        .map_err(|e| internal(e.into()))?
        .map_err(internal)?;
    match op {
        Some(op) => Ok(Json(op).into_response()),
        None => Err(ApiError::new(StatusCode::NOT_FOUND, format!("no operation {id}"))),
    }
}

pub async fn api_history(State(state): State<AdminState>) -> Result<Json<serde_json::Value>, ApiError> {
    let store = store(&state)?;
    let ops = tokio::task::spawn_blocking(move || store.patient_ops(HISTORY_LIMIT))
        .await
        .map_err(|e| internal(e.into()))?
        .map_err(internal)?;
    Ok(Json(serde_json::json!({ "editable": state.opts.allow_patient_edit, "ops": ops })))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::super::sop_class_routes::tests::{gateway, request, serve_with, OPEN_CSRF};
    use crate::archive::ArchiveStore;

    /// A gateway with an archive holding two patients, one of them twice
    /// spelled differently.
    fn archive_gateway(dir: &tempfile::TempDir) -> Arc<crate::tui::GatewayState> {
        use crate::archive::extract_instance_metadata;
        let store = Arc::new(ArchiveStore::open(dir.path().to_path_buf()).unwrap());
        for (sop, study, name, id) in [
            ("1.1.1", "1.1", "UNKNOWN^TRAUMA", "TMP1"),
            ("1.2.1", "1.2", "UNKNOWN^TRAUMA", "TMP1"),
            ("2.1.1", "2.1", "MUELLER^HANS", "REAL"),
        ] {
            let bytes = instance(sop, study, name, id);
            let obj = crate::dimse::scp::pdu::read_sparse_dataset(
                &bytes,
                "1.2.840.10008.1.2.1",
                crate::archive::ARCHIVE_INDEXED_TAGS,
                crate::dimse::scp::mapping::TAG_TREATMENT_SITE,
            )
            .unwrap();
            let meta = extract_instance_metadata(&obj).unwrap();
            store.store_instance(&bytes, "1.2.840.10008.1.2.1", &meta).unwrap();
        }
        let gateway = gateway();
        gateway.set_archive_store(store);
        gateway
    }

    fn instance(sop: &str, study: &str, name: &str, id: &str) -> Vec<u8> {
        use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
        let mut obj = dicom_object::InMemDicomObject::new_empty();
        let mut put = |tag: Tag, vr: VR, v: &str| obj.put(DataElement::new(tag, vr, PrimitiveValue::from(v)));
        put(Tag(0x0008, 0x0016), VR::UI, "1.2.840.10008.5.1.4.1.1.2");
        put(Tag(0x0008, 0x0018), VR::UI, sop);
        put(Tag(0x0010, 0x0010), VR::PN, name);
        put(Tag(0x0010, 0x0020), VR::LO, id);
        put(Tag(0x0020, 0x000D), VR::UI, study);
        put(Tag(0x0020, 0x000E), VR::UI, &format!("{study}.9"));
        crate::dimse::scp::pdu::encode_dataset(&obj, "1.2.840.10008.1.2.1").unwrap()
    }

    const MERGE: &str = r#"{"kind":"merge","patients":["TMP1","REAL"],
        "values":{"patient_id":"REAL","patient_name":"MUELLER^HANS","issuer_of_patient_id":"",
                  "patient_birth_date":"","patient_sex":""}}"#;

    #[tokio::test(flavor = "multi_thread")]
    async fn the_page_lists_patients_but_changes_nothing_while_switched_off() {
        let dir = tempfile::TempDir::new().unwrap();
        let addr = serve_with(archive_gateway(&dir), Vec::new(), false).await;

        let (status, body) = request(addr, "GET", "/patients", None, "").await;
        assert_eq!(status, 200);
        assert!(body.contains("assets/patients.js"));
        let (status, body) = request(addr, "GET", "/api/patients", None, "").await;
        assert_eq!(status, 200, "{body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list["editable"], false);
        assert_eq!(list["patients"].as_array().unwrap().len(), 2);

        let (status, _) = request(addr, "POST", "/api/patients/ops", Some(OPEN_CSRF), MERGE).await;
        assert_eq!(status, 405);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_merge_runs_and_can_be_undone() {
        let dir = tempfile::TempDir::new().unwrap();
        let addr = serve_with(archive_gateway(&dir), Vec::new(), true).await;

        let (status, _) = request(addr, "POST", "/api/patients/ops", None, MERGE).await;
        assert_eq!(status, 403, "a change needs the CSRF token");

        let (status, body) = request(addr, "POST", "/api/patients/preview", Some(OPEN_CSRF), r#"{"patients":["TMP1"]}"#).await;
        assert_eq!(status, 200, "{body}");
        let preview: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(preview["studies"], 2);

        let (status, body) = request(addr, "POST", "/api/patients/ops", Some(OPEN_CSRF), MERGE).await;
        assert_eq!(status, 200, "{body}");
        let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_i64().unwrap();
        let op = wait(addr, id).await;
        assert_eq!(op["state"], "done");
        assert_eq!(op["changed"], 2);
        assert_eq!(op["can_undo"], true);

        let (_, body) = request(addr, "GET", "/api/patients", None, "").await;
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(list["patients"].as_array().unwrap().len(), 1);

        let (status, body) = request(addr, "POST", &format!("/api/patients/ops/{id}/undo"), Some(OPEN_CSRF), "").await;
        assert_eq!(status, 200, "{body}");
        let undo = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_i64().unwrap();
        assert_eq!(wait(addr, undo).await["state"], "done");
        let (_, body) = request(addr, "GET", "/api/patients/ops", None, "").await;
        let history: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(history["ops"].as_array().unwrap().len(), 2);
        assert_eq!(history["ops"][1]["undone_by"], undo);
    }

    async fn wait(addr: std::net::SocketAddr, id: i64) -> serde_json::Value {
        for _ in 0..100 {
            let (_, body) = request(addr, "GET", &format!("/api/patients/ops/{id}"), None, "").await;
            let op: serde_json::Value = serde_json::from_str(&body).unwrap();
            if op["state"] != "running" {
                return op;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("operation {id} did not finish");
    }
}
