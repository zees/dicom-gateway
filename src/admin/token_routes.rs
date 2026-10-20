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
//! `/api/backend/auth-token`: replace the relaying backend's fallback token at
//! runtime, without a restart (plan 40).
//!
//! A machine API for a rotator script, not for the browser: served only with
//! `[admin] allow_token_api`, and exempt from the session login and the CSRF
//! header (see `server::is_machine_api`). The token is kept in memory only and
//! never echoed back — the answers carry a fingerprint instead.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    extract::{ConnectInfo, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use tracing::info;

use super::server::{AdminState, ApiError};
use crate::backend::FallbackToken;
use crate::backend::token::TokenStatus;

#[derive(Deserialize)]
pub(super) struct PutRequest {
    token: String,
}

fn fallback(state: &AdminState) -> Result<Arc<FallbackToken>, ApiError> {
    state.gateway.fallback_token.get().cloned().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "this instance's backend presents no token: it is not a DICOMweb or DIMSE relay",
        )
    })
}

/// What the backend currently falls back to.
pub(super) async fn get_token(State(state): State<AdminState>) -> Result<Json<TokenStatus>, ApiError> {
    Ok(Json(fallback(&state)?.status()))
}

/// Replace the fallback token now. Idle DIMSE associations opened with the
/// old one are released; operations under way finish on it.
pub(super) async fn put_token(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(request): Json<PutRequest>,
) -> Result<Json<TokenStatus>, ApiError> {
    let status = fallback(&state)?
        .set(&request.token)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e))?;
    info!(peer = %peer, backend = status.backend, fingerprint = status.fingerprint.as_deref().unwrap_or(""),
          "Backend fallback token replaced through the admin API");
    Ok(Json(status))
}

/// Drop the runtime token: the `config.toml` value, if any, applies again.
pub(super) async fn delete_token(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<TokenStatus>, ApiError> {
    let status = fallback(&state)?.clear();
    info!(peer = %peer, backend = status.backend, source = status.source,
          fingerprint = status.fingerprint.as_deref().unwrap_or(""),
          "Backend fallback token reset through the admin API");
    Ok(Json(status))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::auth::Account;
    use super::super::sop_class_routes::tests::{gateway, request, serve_token_api};
    use crate::backend::FallbackToken;

    const PATH: &str = "/api/backend/auth-token";

    #[tokio::test(flavor = "multi_thread")]
    async fn put_get_delete_without_a_session_or_csrf_token() {
        let gateway = gateway();
        let token = Arc::new(FallbackToken::new("dicomweb", Some("from-config")));
        gateway.set_fallback_token(Arc::clone(&token));
        let accounts = vec![Account { name: "op".to_string(), hash: "unused".to_string() }];
        let addr = serve_token_api(gateway, accounts, true).await;

        let (status, body) = request(addr, "GET", PATH, None, "").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""source":"config""#), "{body}");

        let (status, body) = request(addr, "PUT", PATH, None, r#"{"token":"rotated-secret"}"#).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""source":"runtime""#), "{body}");
        assert!(!body.contains("rotated-secret"), "the token is never echoed: {body}");
        assert_eq!(token.current().as_deref(), Some("rotated-secret"));

        let (status, body) = request(addr, "DELETE", PATH, None, "").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""source":"config""#), "{body}");
        assert_eq!(token.current().as_deref(), Some("from-config"));

        let (status, _) = request(addr, "GET", "/api/snapshot", None, "").await;
        assert_eq!(status, 401, "the rest of the UI still needs a session");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unusable_token_is_refused() {
        let gateway = gateway();
        let token = Arc::new(FallbackToken::new("dimse", Some("kept")));
        gateway.set_fallback_token(Arc::clone(&token));
        let addr = serve_token_api(gateway, Vec::new(), true).await;

        let (status, _) = request(addr, "PUT", PATH, None, r#"{"token":""}"#).await;
        assert_eq!(status, 400);
        let (status, _) = request(addr, "PUT", PATH, None, r#"{"token":"a b"}"#).await;
        assert_eq!(status, 400);
        assert_eq!(token.current().as_deref(), Some("kept"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn without_a_relaying_backend_it_conflicts() {
        let addr = serve_token_api(gateway(), Vec::new(), true).await;
        let (status, _) = request(addr, "GET", PATH, None, "").await;
        assert_eq!(status, 409);
        let (status, _) = request(addr, "PUT", PATH, None, r#"{"token":"t"}"#).await;
        assert_eq!(status, 409);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn switched_off_it_is_not_found() {
        let gateway = gateway();
        let token = Arc::new(FallbackToken::new("dicomweb", Some("from-config")));
        gateway.set_fallback_token(Arc::clone(&token));
        let addr = serve_token_api(gateway, Vec::new(), false).await;
        for method in ["GET", "PUT", "DELETE"] {
            let (status, _) = request(addr, method, PATH, None, r#"{"token":"t"}"#).await;
            assert_eq!(status, 404, "{method}");
        }
        assert_eq!(token.current().as_deref(), Some("from-config"));
    }
}
