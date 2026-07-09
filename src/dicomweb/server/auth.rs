/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Axum middleware: Bearer-token authentication for the DICOMWeb HTTP frontend.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{app_state::AppState, auth};

/// Validated Bearer token, inserted into request extensions by [`require_auth`].
///
/// Downstream handlers can extract `Extension<Option<AuthToken>>` to retrieve
/// the raw token string and forward it to the backend.
#[derive(Clone)]
pub struct AuthToken(pub String);

pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let Some(auth_cfg) = state.auth.as_deref() else {
        request.extensions_mut().insert(None::<AuthToken>);
        return next.run(request).await;
    };

    let token = match request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_owned)
    {
        Some(t) => t,
        None => return StatusCode::UNAUTHORIZED.into_response(),
    };

    if auth::validate_token(auth_cfg, &token).is_err() {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    request.extensions_mut().insert(Some(AuthToken(token)));
    next.run(request).await
}
