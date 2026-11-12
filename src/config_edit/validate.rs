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
//! Warnings an editor shows before a configuration reaches a gateway.
//!
//! These mirror the gateway's own fail-closed startup rules, so a configuration
//! that would refuse to start is flagged while it is still being written rather
//! than after a service restart has already taken the listener down.

use crate::config::{AdminConfig, AdminUserConfig, DimseService, FrontendClientAuthMode};

use super::draft::{AdminEdit, ConfigDraft, RETRIEVE_METHODS};

/// The `[frontend]` TLS fields as an editor holds them: text and toggles, not a
/// parsed configuration, because half of them are routinely mid-edit.
#[derive(Debug, Clone, Default)]
pub struct FrontendTlsDraft {
    pub dimse_active: bool,
    pub dicomweb_active: bool,
    pub tls_dimse_enabled: bool,
    pub tls_dicomweb_enabled: bool,
    pub tls_cert: String,
    pub tls_key: String,
    pub tls_client_ca: String,
    pub client_auth_dimse: FrontendClientAuthMode,
    pub client_auth_dicomweb: FrontendClientAuthMode,
}

/// Everything wrong with the frontend's TLS settings, in the order an operator
/// would want to fix it.
pub fn frontend_tls_warnings(draft: &FrontendTlsDraft) -> Vec<String> {
    let mut warnings = Vec::new();

    let missing_material =
        draft.tls_cert.trim().is_empty() || draft.tls_key.trim().is_empty();

    if draft.dimse_active && draft.tls_dimse_enabled && missing_material {
        warnings.push("DIMSE frontend TLS is enabled but cert/key files are missing".to_string());
    }
    if draft.dicomweb_active && draft.tls_dicomweb_enabled && missing_material {
        warnings
            .push("DICOMWeb frontend TLS is enabled but cert/key files are missing".to_string());
    }

    // Client-certificate authentication (mTLS) — mirror the gateway's
    // fail-closed startup rules so a config that will not start is flagged at
    // save time.
    let mut client_auth_active = false;
    for (label, mode, tls_enabled, active) in [
        (
            "DIMSE",
            draft.client_auth_dimse,
            draft.tls_dimse_enabled,
            draft.dimse_active,
        ),
        (
            "DICOMWeb",
            draft.client_auth_dicomweb,
            draft.tls_dicomweb_enabled,
            draft.dicomweb_active,
        ),
    ] {
        if !active || !mode.enabled() {
            continue;
        }
        client_auth_active = true;
        if !tls_enabled {
            warnings.push(format!(
                "{label} client cert auth is set but TLS is disabled for that listener"
            ));
        } else if missing_material {
            warnings.push(format!(
                "{label} client cert auth requires the TLS cert/key files"
            ));
        }
    }

    if client_auth_active {
        let ca = draft.tls_client_ca.trim();
        if ca.is_empty() {
            warnings
                .push("client cert auth is set but no client CA file is configured".to_string());
        } else if let Some(w) = client_ca_file_warning(ca) {
            warnings.push(w);
        }
    }

    warnings
}

/// What the switched-off services leave unable to work.
pub fn service_warnings(draft: &ConfigDraft) -> Vec<String> {
    let mut warnings = Vec::new();

    let dimse_frontend = draft.frontend.mode == 0 || draft.frontend.mode == 2;
    if dimse_frontend
        && DimseService::ALL.iter().all(|s| !draft.scp.services.is_enabled(s.id()))
    {
        warnings.push(
            "every DIMSE frontend service is disabled, which the gateway refuses to start with"
                .to_string(),
        );
    }

    // The DIMSE backend retrieves with whichever of C-GET and C-MOVE is on.
    if draft.backend.mode == 2 {
        let services = &draft.dimse_client.services;
        let configured = RETRIEVE_METHODS[draft.dimse_client.retrieve_method.min(1)];
        let other = RETRIEVE_METHODS[1 - draft.dimse_client.retrieve_method.min(1)];
        let effective = if services.is_enabled(configured) {
            Some(configured)
        } else if services.is_enabled(other) {
            warnings.push(format!(
                "DIMSE backend: retrieve method {configured} is disabled, so retrieves use {other}"
            ));
            Some(other)
        } else {
            warnings.push("DIMSE backend: C-GET and C-MOVE are both disabled, so every retrieve fails".to_string());
            None
        };

        // Either route into C-MOVE needs somewhere for the PACS to send to,
        // and the gateway refuses to start without it — so this is a live hint
        // for a save that is going to be rejected, not advice.
        if effective == Some("c_move") && draft.dimse_client.move_aet.trim().is_empty() {
            warnings.push("DIMSE backend: retrieving by C-MOVE needs a C-MOVE destination AE".to_string());
        }
    }

    warnings
}

/// What the archive's allowed callers let through that the operator may not
/// have meant to.
///
/// A caller entry matches on each field it has, so one with neither an AE
/// title nor an IP matches everybody. That is what an added row left empty
/// turns into on save.
pub fn allowed_caller_warnings(draft: &ConfigDraft) -> Vec<String> {
    let archive = &draft.archive;
    if draft.backend.mode != 0 || archive.accept_any_aet {
        return Vec::new();
    }
    let blank = archive
        .allowed_callers
        .iter()
        .any(|c| c.aet.trim().is_empty() && c.ip.trim().is_empty());
    if blank {
        vec!["archive: an allowed caller with neither AE title nor IP admits every caller".to_string()]
    } else {
        Vec::new()
    }
}

/// Eagerly check that a client CA path is readable PEM with at least one
/// certificate, so misconfiguration surfaces at save time instead of at the
/// gateway's (fail-closed) startup.
pub fn client_ca_file_warning(path: &str) -> Option<String> {
    match std::fs::read(path) {
        Err(e) => Some(format!("client CA file {path} cannot be read: {e}")),
        Ok(pem) => {
            let certs: Result<Vec<_>, _> = rustls_pemfile::certs(&mut pem.as_slice()).collect();
            match certs {
                Err(_) => Some(format!("client CA file {path} is not valid certificate PEM")),
                Ok(v) if v.is_empty() => {
                    Some(format!("client CA file {path} contains no certificates"))
                }
                Ok(_) => None,
            }
        }
    }
}

/// Everything that would stop the browser UI coming up, plus the one thing that
/// would let it up too easily.
///
/// The refusals are not re-derived here: the draft is turned into an
/// [`AdminConfig`] and asked the same question the gateway asks at startup, so
/// the editor cannot drift into calling a configuration fine that the gateway
/// then refuses.
///
/// `accounts` is how many `[[admin.users]]` entries the file carries. The
/// editor does not edit them — `dicom-gateway admin passwd` writes the hash —
/// but whether there are any decides whether the listener starts.
pub fn admin_warnings(admin: &AdminEdit, accounts: usize) -> Vec<String> {
    if !admin.enabled {
        return Vec::new();
    }

    let non_empty = |s: &String| {
        let t = s.trim();
        (!t.is_empty()).then(|| std::path::PathBuf::from(t))
    };

    let probe = AdminConfig {
        enabled: true,
        bind_addr: admin.bind_addr.trim().to_string(),
        tls_cert: non_empty(&admin.tls_cert),
        tls_key: non_empty(&admin.tls_key),
        // Only the count matters to the refusal rules, and a non-empty hash is
        // what makes an account usable — the value itself is never inspected.
        users: (0..accounts)
            .map(|_| AdminUserConfig {
                name: String::new(),
                password_hash: "placeholder".to_string(),
                audit_reader: false,
            })
            .collect(),
        allow_network_without_login: admin.allow_network_without_login,
        allow_network_without_tls: admin.allow_network_without_tls,
        ..Default::default()
    };

    let mut warnings: Vec<String> = probe.listen_refusal().into_iter().collect();
    let refused = !warnings.is_empty();

    // Not a refusal: loopback with no account is the deliberate bootstrap mode,
    // and a waived login off loopback was asked for explicitly. Both are still
    // worth saying out loud — "only loopback" quietly stops being true the
    // moment someone puts a port forward or an SSH tunnel in front of it.
    if !refused && accounts == 0 {
        match probe.socket_addr() {
            Ok(addr) if addr.ip().is_loopback() => warnings.push(
                "The admin UI has no accounts, so anyone who can reach it on this \
                 machine gets in. Add one with: dicom-gateway admin passwd <name>"
                    .to_string(),
            ),
            Ok(_) => warnings.push(
                "The admin UI is served across the network without a login \
                 (allow_network_without_login), so anyone who can reach its port \
                 gets in. Use this on a closed test network only."
                    .to_string(),
            ),
            Err(_) => {}
        }
    }

    if !refused
        && probe.tls_material().is_none()
        && probe.socket_addr().is_ok_and(|addr| !addr.ip().is_loopback())
    {
        warnings.push(
            "The admin UI is served across the network without TLS \
             (allow_network_without_tls), so its pages and any login travel in \
             clear. Use this on a closed test network only."
                .to_string(),
        );
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_allowed_caller_is_flagged() {
        use crate::config_edit::draft::AllowedCallerEdit;

        let mut draft = ConfigDraft::new();
        draft.backend.mode = 0; // archive
        draft.archive.accept_any_aet = false;
        draft.archive.allowed_callers.push(AllowedCallerEdit { aet: "CT1".into(), ip: String::new() });
        assert!(allowed_caller_warnings(&draft).is_empty());

        draft.archive.allowed_callers.push(AllowedCallerEdit { aet: " ".into(), ip: String::new() });
        assert_eq!(allowed_caller_warnings(&draft).len(), 1);

        // Accepting everybody anyway makes the list, and the warning, moot.
        draft.archive.accept_any_aet = true;
        assert!(allowed_caller_warnings(&draft).is_empty());
    }

    #[test]
    fn a_disabled_retrieve_method_is_said_out_loud() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 2; // dimse
        assert!(service_warnings(&draft).is_empty());

        draft.dimse_client.services.set_enabled("c_get", false);
        let warnings = service_warnings(&draft);
        assert!(warnings.iter().any(|w| w.contains("retrieves use c_move")), "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("C-MOVE destination AE")), "{warnings:?}");

        draft.dimse_client.services.set_enabled("c_move", false);
        let warnings = service_warnings(&draft);
        assert!(warnings.iter().any(|w| w.contains("every retrieve fails")), "{warnings:?}");
    }

    /// Choosing C-MOVE outright needs the destination AE just as much as
    /// falling back to it does.
    #[test]
    fn a_chosen_c_move_without_a_destination_ae_is_flagged() {
        let mut draft = ConfigDraft::new();
        draft.backend.mode = 2; // dimse
        draft.dimse_client.retrieve_method = 1; // c_move
        let warnings = service_warnings(&draft);
        assert!(warnings.iter().any(|w| w.contains("C-MOVE destination AE")), "{warnings:?}");

        draft.dimse_client.move_aet = "GWMOVE".into();
        assert!(service_warnings(&draft).is_empty());
    }

    #[test]
    fn an_scp_with_nothing_enabled_is_flagged() {
        let mut draft = ConfigDraft::new();
        for service in DimseService::ALL {
            draft.scp.services.set_enabled(service.id(), false);
        }
        let warnings = service_warnings(&draft);
        assert!(warnings.iter().any(|w| w.contains("every DIMSE frontend service")), "{warnings:?}");
    }

    fn tls_enabled_draft() -> FrontendTlsDraft {
        FrontendTlsDraft {
            dimse_active: true,
            dicomweb_active: true,
            tls_dimse_enabled: true,
            tls_dicomweb_enabled: true,
            tls_cert: "cert.pem".into(),
            tls_key: "key.pem".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_complete_tls_setup_warns_about_nothing() {
        assert!(frontend_tls_warnings(&tls_enabled_draft()).is_empty());
    }

    #[test]
    fn tls_without_material_is_flagged_per_listener() {
        let draft = FrontendTlsDraft {
            tls_cert: String::new(),
            ..tls_enabled_draft()
        };
        let warnings = frontend_tls_warnings(&draft);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("DIMSE"));
        assert!(warnings[1].contains("DICOMWeb"));
    }

    #[test]
    fn an_inactive_listener_is_not_warned_about() {
        // Warning about a listener the operator is not running would train
        // them to ignore the banner.
        let draft = FrontendTlsDraft {
            dimse_active: false,
            tls_cert: String::new(),
            ..tls_enabled_draft()
        };
        let warnings = frontend_tls_warnings(&draft);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("DICOMWeb"));
    }

    #[test]
    fn client_auth_without_tls_is_flagged() {
        let draft = FrontendTlsDraft {
            tls_dimse_enabled: false,
            client_auth_dimse: FrontendClientAuthMode::Required,
            tls_client_ca: String::new(),
            ..tls_enabled_draft()
        };
        let warnings = frontend_tls_warnings(&draft);
        assert!(
            warnings.iter().any(|w| w.contains("TLS is disabled")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("no client CA file")),
            "{warnings:?}"
        );
    }

    #[test]
    fn client_auth_off_needs_no_ca() {
        let draft = FrontendTlsDraft {
            client_auth_dimse: FrontendClientAuthMode::Off,
            client_auth_dicomweb: FrontendClientAuthMode::Off,
            tls_client_ca: String::new(),
            ..tls_enabled_draft()
        };
        assert!(frontend_tls_warnings(&draft).is_empty());
    }

    #[test]
    fn a_missing_ca_file_is_reported_rather_than_assumed_good() {
        let warning = client_ca_file_warning("/nonexistent/ca.pem").expect("must warn");
        assert!(warning.contains("cannot be read"), "{warning}");
    }

    #[test]
    fn a_non_certificate_ca_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ca.pem");
        std::fs::write(&path, b"this is not a certificate").unwrap();
        let warning = client_ca_file_warning(path.to_str().unwrap()).expect("must warn");
        assert!(warning.contains("no certificates"), "{warning}");
    }

    fn admin(bind: &str, cert: &str, key: &str) -> AdminEdit {
        AdminEdit {
            enabled: true,
            bind_addr: bind.to_string(),
            tls_cert: cert.to_string(),
            tls_key: key.to_string(),
            // Supplied per call: `admin_warnings` is told the count explicitly,
            // so the field carried on the draft is not what is under test here.
            accounts: 0,
            allow_network_without_login: false,
            allow_network_without_tls: false,
            ..Default::default()
        }
    }

    #[test]
    fn a_disabled_admin_ui_is_not_warned_about() {
        let off = AdminEdit { enabled: false, bind_addr: "0.0.0.0:8443".into(), ..Default::default() };
        assert!(admin_warnings(&off, 0).is_empty());
    }

    #[test]
    fn a_lan_admin_ui_without_tls_is_flagged() {
        let warnings = admin_warnings(&admin("0.0.0.0:8443", "", ""), 1);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("TLS"), "got: {warnings:?}");
    }

    #[test]
    fn a_lan_admin_ui_without_an_account_is_flagged() {
        let warnings = admin_warnings(&admin("10.0.0.5:8443", "/etc/gw/admin.pem", "/etc/gw/admin.key"), 0);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("admin.users"), "got: {warnings:?}");
    }

    #[test]
    fn a_lan_admin_ui_with_a_waived_login_is_accepted_but_said_out_loud() {
        let edit = AdminEdit {
            allow_network_without_login: true,
            ..admin("10.0.0.5:8443", "/etc/gw/admin.pem", "/etc/gw/admin.key")
        };
        let warnings = admin_warnings(&edit, 0);
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(warnings[0].contains("without a login"), "got: {warnings:?}");
    }

    #[test]
    fn a_lan_admin_ui_with_tls_waived_is_accepted_but_said_out_loud() {
        let edit = AdminEdit {
            allow_network_without_tls: true,
            ..admin("0.0.0.0:8443", "", "")
        };
        let warnings = admin_warnings(&edit, 1);
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(warnings[0].contains("without TLS"), "got: {warnings:?}");
    }

    #[test]
    fn both_waivers_are_each_said_out_loud() {
        let edit = AdminEdit {
            allow_network_without_login: true,
            allow_network_without_tls: true,
            ..admin("0.0.0.0:8443", "", "")
        };
        let warnings = admin_warnings(&edit, 0);
        assert_eq!(warnings.len(), 2, "got: {warnings:?}");
        assert!(warnings[0].contains("without a login"), "got: {warnings:?}");
        assert!(warnings[1].contains("without TLS"), "got: {warnings:?}");
    }

    #[test]
    fn a_lan_admin_ui_with_tls_and_an_account_is_accepted() {
        let warnings = admin_warnings(&admin("10.0.0.5:8443", "/etc/gw/admin.pem", "/etc/gw/admin.key"), 1);
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn an_accountless_loopback_ui_is_allowed_but_said_out_loud() {
        // Not a refusal — this is the deliberate bootstrap mode — but "only
        // loopback" stops being true the moment someone adds an SSH tunnel.
        let warnings = admin_warnings(&admin("127.0.0.1:8443", "", ""), 0);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("admin passwd"), "got: {warnings:?}");
    }

    #[test]
    fn a_loopback_ui_with_an_account_is_quiet() {
        assert!(admin_warnings(&admin("127.0.0.1:8443", "", ""), 1).is_empty());
    }

    #[test]
    fn an_unparseable_bind_addr_is_reported_rather_than_ignored() {
        let warnings = admin_warnings(&admin("8443", "", ""), 1);
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
    }

}
