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

use tracing::warn;

use crate::{app_state::AppState, audit::AlertKind, auth, frontend_tls::PeerCertificate};

/// Bearer token, inserted into request extensions by [`require_auth`].
///
/// Downstream handlers can extract `Extension<Option<AuthToken>>` to retrieve
/// the raw token string and forward it to the backend.
#[derive(Clone)]
pub struct AuthToken(pub String);

/// What the gateway itself verified about the caller, for the audit trail:
/// the subject of a token it validated, else the CN of the client certificate
/// the TLS handshake checked. `None` when it verified nothing. Inserted by
/// [`require_auth`] on every request it lets through.
#[derive(Clone, Debug, Default)]
pub struct VerifiedIdentity(pub Option<String>);

impl VerifiedIdentity {
    /// The caller at `addr` as an audit participant.
    pub fn caller(&self, addr: &std::net::SocketAddr) -> crate::audit::Actor {
        crate::audit::Actor::http_client(addr.ip().to_string(), self.0.clone())
    }
}

/// [`VerifiedIdentity`] from a request's extensions; empty when the route is
/// not behind [`require_auth`].
pub fn verified_identity(identity: Option<axum::Extension<VerifiedIdentity>>) -> VerifiedIdentity {
    identity.map(|axum::Extension(id)| id).unwrap_or_default()
}

/// Who takes part in a request, for its audit records; `None` when nothing
/// is audited.
pub fn audit_parties(
    state: &AppState,
    addr: &std::net::SocketAddr,
    identity: Option<axum::Extension<VerifiedIdentity>>,
    token: Option<&str>,
) -> Option<crate::audit::context::Parties> {
    let ctx = state.gateway.audit()?;
    let caller = verified_identity(identity).caller(addr);
    Some(crate::audit::context::Parties::new(
        ctx,
        caller,
        state.backend.audit_node(),
        state.backend.audit_credential(token),
    ))
}

/// Record a refused request as a Security Alert (plan 43), rate-limited per
/// peer. `certificate_cn` is what the TLS handshake verified, if anything.
fn alert_refused(
    state: &AppState,
    request: &axum::extract::Request,
    kind: AlertKind,
    certificate_cn: Option<String>,
    why: &str,
) {
    let Some(audit) = state.gateway.audit() else { return };
    let Some(addr) = request.extensions().get::<axum::extract::ConnectInfo<std::net::SocketAddr>>() else { return };
    let ip = addr.0.ip().to_string();
    let detail = format!("{} {} refused: {why}", request.method(), request.uri().path());
    audit.peer_alert(kind, &ip, crate::audit::Actor::http_client(ip.clone(), certificate_cn), detail);
}

/// Archive backend: validate the Bearer token against the registered client list
/// and reject unrecognized ones. Gateway backends: never reject — the token is a
/// credential for the backend target, not for this gateway, so it is extracted
/// and relayed unchecked (and unconditionally, whether or not `[auth]` exists).
pub async fn require_auth(
    State(state): State<Arc<AppState>>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::to_owned);
    let certificate_cn = request
        .extensions()
        .get::<PeerCertificate>()
        .and_then(|peer| peer.common_name.clone());

    if !state.enforce_auth {
        request.extensions_mut().insert(bearer.map(AuthToken));
        request.extensions_mut().insert(VerifiedIdentity(certificate_cn));
        return next.run(request).await;
    }

    let Some(auth_cfg) = state.auth.as_deref() else {
        request.extensions_mut().insert(None::<AuthToken>);
        request.extensions_mut().insert(VerifiedIdentity(certificate_cn));
        return next.run(request).await;
    };

    let Some(token) = bearer else {
        alert_refused(&state, &request, AlertKind::UseOfRestrictedFunction, certificate_cn, "no token presented");
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let Ok(subject) = auth::validate_token(auth_cfg, &token) else {
        let why = "the token is not recognised or has expired";
        alert_refused(&state, &request, AlertKind::UseOfRestrictedFunction, certificate_cn, why);
        return StatusCode::UNAUTHORIZED.into_response();
    };

    // Identity binding (plan 31): a client certificate has to name the AE
    // title the token was issued for.
    if let Err(reason) = auth::certificate_matches_token(Some(auth_cfg), Some(&subject), certificate_cn.as_deref()) {
        warn!(path = %request.uri().path(), reason = %reason, "DICOMweb request refused");
        alert_refused(&state, &request, AlertKind::NodeAuthentication, certificate_cn, &reason.to_string());
        return StatusCode::FORBIDDEN.into_response();
    }

    request.extensions_mut().insert(Some(AuthToken(token)));
    request.extensions_mut().insert(VerifiedIdentity(Some(subject)));
    next.run(request).await
}
