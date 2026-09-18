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
pub struct PresentedIdentity(Arc<Mutex<Option<UserIdentity>>>);

impl PresentedIdentity {
    pub fn get(&self) -> Option<UserIdentity> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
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
        _calling_ae_title: &str,
        _called_ae_title: &str,
        user_identity: Option<&UserIdentity>,
    ) -> Result<(), AssociationRJServiceUserReason> {
        *self.presented.0.lock().unwrap_or_else(|e| e.into_inner()) = user_identity.cloned();

        let Some(auth_cfg) = self.auth.as_deref() else {
            return Ok(());
        };

        let identity = user_identity
            .ok_or(AssociationRJServiceUserReason::NoReasonGiven)?;

        match identity.identity_type() {
            UserIdentityType::Jwt => {}
            _ => return Err(AssociationRJServiceUserReason::NoReasonGiven),
        }

        let primary_field = identity.primary_field();
        let token = std::str::from_utf8(&primary_field)
            .map_err(|_| AssociationRJServiceUserReason::NoReasonGiven)?;

        auth::validate_token(auth_cfg, token)
            .map(|_| ())
            .map_err(|_| AssociationRJServiceUserReason::NoReasonGiven)
    }
}
