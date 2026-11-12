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
//! DIMSE association access control: validates JWT User Identity sub-items.

use std::sync::{Arc, Mutex};

use dicom_ul::{
    association::server::AccessControl,
    pdu::{AssociationRJServiceUserReason, UserIdentity, UserIdentityType},
};
use tracing::warn;

use crate::{auth, config::AuthConfig};

/// DIMSE access control enforcer.
///
/// When `auth` is `Some`, associations must present a JWT via PS3.7 D.3.3.7
/// User Identity Negotiation (`IdentityType = 5`).
/// When `auth` is `None`, all associations are accepted (pass-through).
pub struct GatewayAccessControl {
    auth: Option<Arc<AuthConfig>>,
    presented: PresentedIdentity,
}

/// The User Identity sub-item the peer's A-ASSOCIATE-RQ carried.
///
/// dicom-ul hands it only to the access-control check: the established
/// association's `user_variables()` are the gateway's own A-ASSOCIATE-AC items,
/// not the peer's. Recorded here so the handler can relay the token onward.
#[derive(Clone, Default)]
pub struct PresentedIdentity {
    identity: Arc<Mutex<Option<UserIdentity>>>,
    /// The AE title the token was issued for, once it has been validated.
    subject: Arc<Mutex<Option<String>>>,
    /// Why the access check refused the association: calling AE title and
    /// reason, for the audit trail.
    refusal: Arc<Mutex<Option<(String, String)>>>,
}

impl PresentedIdentity {
    /// The calling AE title and the reason, when the access check refused.
    pub fn refusal(&self) -> Option<(String, String)> {
        self.refusal.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn get(&self) -> Option<UserIdentity> {
        self.identity.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The validated token's subject: `None` when no token was checked.
    pub fn subject(&self) -> Option<String> {
        self.subject.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The token, when the identity presented was a JWT.
    pub fn jwt(&self) -> Option<String> {
        self.get()
            .filter(|id| id.identity_type() == UserIdentityType::Jwt)
            .and_then(|id| String::from_utf8(id.primary_field()).ok())
    }
}

impl GatewayAccessControl {
    pub fn new(auth: Option<Arc<AuthConfig>>) -> Self {
        Self { auth, presented: PresentedIdentity::default() }
    }

    /// Filled in once the association request has been checked.
    pub fn presented_identity(&self) -> PresentedIdentity {
        self.presented.clone()
    }
}

impl AccessControl for GatewayAccessControl {
    fn check_access(
        &self,
        _this_ae_title: &str,
        calling_ae_title: &str,
        _called_ae_title: &str,
        user_identity: Option<&UserIdentity>,
    ) -> Result<(), AssociationRJServiceUserReason> {
        *self.presented.identity.lock().unwrap_or_else(|e| e.into_inner()) = user_identity.cloned();

        let Some(auth_cfg) = self.auth.as_deref() else {
            return Ok(());
        };
        let refuse = |reason: &str, code| {
            let calling = calling_ae_title.trim().to_string();
            *self.presented.refusal.lock().unwrap_or_else(|e| e.into_inner()) = Some((calling, reason.to_string()));
            code
        };

        let identity = user_identity
            .ok_or_else(|| refuse("no token presented", AssociationRJServiceUserReason::NoReasonGiven))?;

        match identity.identity_type() {
            UserIdentityType::Jwt => {}
            _ => return Err(refuse("the user identity is not a JWT", AssociationRJServiceUserReason::NoReasonGiven)),
        }

        let primary_field = identity.primary_field();
        let token = std::str::from_utf8(&primary_field)
            .map_err(|_| refuse("the token is not UTF-8", AssociationRJServiceUserReason::NoReasonGiven))?;

        let subject = auth::validate_token(auth_cfg, token).map_err(|_| {
            warn!(calling_ae = %calling_ae_title.trim(), "Association refused: the token is not recognised or has expired");
            refuse("the token is not recognised or has expired", AssociationRJServiceUserReason::NoReasonGiven)
        })?;

        // Identity binding (plan 31): a token opens associations only for the
        // AE title it was issued for.
        if auth_cfg.bind_identity && calling_ae_title.trim() != subject {
            warn!(
                calling_ae = %calling_ae_title.trim(),
                token_for = %subject,
                "Association refused: the calling AE title is not the one the token was issued for \
                 ([auth] bind_identity)"
            );
            return Err(refuse(
                "the calling AE title is not the one the token was issued for",
                AssociationRJServiceUserReason::CallingAETitleNotRecognized,
            ));
        }

        *self.presented.subject.lock().unwrap_or_else(|e| e.into_inner()) = Some(subject);
        Ok(())
    }
}
