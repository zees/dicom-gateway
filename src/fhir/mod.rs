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
//! FHIR R4 frontend — Patient and ImagingStudy resources over the local archive.
//!
//! Only available when `backend.mode = "archive"`.  Configure with a
//! **top-level** `[fhir]` section (not under `[frontend]`):
//!
//! ```toml
//! [fhir]
//! mode = "local"                                    # default
//! path = "/fhir"                                    # default
//! dicomweb_endpoint_url = "http://host:8080/dicomweb"
//! ```
//!
//! Supported endpoints:
//! - `GET    /fhir/metadata`           → CapabilityStatement
//! - `GET    /fhir/Patient`            → Bundle (search)
//! - `GET    /fhir/Patient/:id`        → Patient (read)
//! - `GET    /fhir/ImagingStudy`       → Bundle (search)
//! - `GET    /fhir/ImagingStudy/:id`   → ImagingStudy (read)
//! - `GET    /fhir/Subscription`       → Bundle (search)
//! - `POST   /fhir/Subscription`       → Subscription (create, rest-hook only)
//! - `GET    /fhir/Subscription/:id`   → Subscription (read)
//! - `DELETE /fhir/Subscription/:id`   → delete

pub mod backend_push;
pub mod handlers;
pub mod mapping;
pub mod subscription;
pub mod types;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, OriginalUri, Request, State},
    http::Method,
    middleware::Next,
    response::Response,
    routing::get,
    Router,
};

use crate::app_state::AppState;
use crate::audit::{context::QUERY_SOP_CLASS, Outcome, QueryPayload};
use crate::dicomweb::server::auth::{audit_parties, VerifiedIdentity};

/// Records every read and search of Patient and ImagingStudy as a Query
/// (plan 43): the request URL is the query, the response status the outcome.
/// They all read the local archive, so there is no backend leg. Subscription
/// routes are not patient data and are not recorded. Layered inside
/// `require_auth`, so the caller's verified identity is known.
pub async fn audit_reads(State(state): State<Arc<AppState>>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let is_resource = path.starts_with("/Patient") || path.starts_with("/ImagingStudy");
    let parties = (request.method() == Method::GET && is_resource)
        .then(|| request.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0))
        .flatten()
        .and_then(|addr| {
            let identity = request.extensions().get::<VerifiedIdentity>().cloned().map(axum::Extension);
            audit_parties(&state, &addr, identity, None)
        });
    let Some(parties) = parties else { return next.run(request).await };
    let uri = request.extensions().get::<OriginalUri>().map_or_else(|| request.uri().clone(), |u| u.0.clone());
    let query = uri.path_and_query().map_or_else(|| uri.path().to_string(), |pq| pq.to_string());

    let response = next.run(request).await;
    let outcome = if response.status().is_success() { Outcome::Success } else { Outcome::SeriousFailure };
    parties.query(QUERY_SOP_CLASS, QueryPayload { bytes: query.into_bytes(), transfer_syntax: None }, None, outcome, false);
    response
}

/// Build the FHIR sub-router with `Arc<AppState>` as its state type.
///
/// State is NOT bound here — the caller's outer router provides it via
/// `.with_state()` so that nesting works without a type mismatch.
pub fn build_fhir_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/metadata", get(handlers::capability_statement))
        .route("/Patient", get(handlers::search_patient))
        .route("/Patient/{id}", get(handlers::read_patient))
        .route("/ImagingStudy", get(handlers::search_imaging_study))
        .route("/ImagingStudy/{id}", get(handlers::read_imaging_study))
        .route("/Subscription",
            get(subscription::list_subscriptions)
                .post(subscription::create_subscription))
        .route("/Subscription/{id}",
            get(subscription::read_subscription)
                .delete(subscription::delete_subscription))
}
