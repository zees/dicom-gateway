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
//! Find the `*.toml` files in a deployment folder and describe each one.

use std::path::{Path, PathBuf};

use dicom_gateway::{
    config::{self, Config},
    instance::Scope,
};

use super::model::{AdminLink, Instance};

/// Scan `folder` for configuration files.
///
/// Every `*.toml` in the directory is a candidate.  A file that fails to parse is kept as a row with
/// its error attached rather than dropped, so a typo shows up as a broken
/// instance instead of a vanished one.
pub fn scan(folder: &Path, default_scope: Scope) -> (Vec<Instance>, Option<String>) {
    let entries = match std::fs::read_dir(folder) {
        Ok(e) => e,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!("Cannot read {}: {e}", folder.display())),
            )
        }
    };

    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "toml"))
        .filter(|p| looks_like_gateway_config(p))
        .collect();
    files.sort();

    if files.is_empty() {
        return (
            Vec::new(),
            Some(format!(
                "No gateway configurations in {}",
                folder.display()
            )),
        );
    }

    let instances = files
        .into_iter()
        .map(|path| describe(&path, default_scope))
        .collect();

    (instances, None)
}

/// Top-level tables and keys that only a gateway configuration has.
///
/// Every field in `Config` has a default, so an unrelated TOML file — a
/// `Cargo.toml`, a `rust-toolchain.toml` — parses cleanly into a *valid*
/// default config. Offering to install a service for one of those is worse
/// than useless, so membership is decided on content rather than extension.
const GATEWAY_KEYS: &[&str] = &[
    "frontend",
    "backend",
    "scp",
    "archive",
    "dicomweb",
    "dimse_client",
    "move_destinations",
    "fhir",
    "auth",
    "observe",
    "log",
];

/// Whether a `.toml` is plausibly a gateway configuration.
///
/// A file that is valid TOML but carries none of the gateway's own keys is
/// skipped silently — it is somebody else's file, not a broken instance. One
/// that *does* look like a config but fails to load is kept and shown with its
/// error, so a typo stays visible.
fn looks_like_gateway_config(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = text.parse::<toml::Table>() else {
        // Unparseable: keep it only if the name suggests it was meant to be a
        // config, so genuine syntax errors surface instead of vanishing.
        return !matches!(
            path.file_name().and_then(|n| n.to_str()),
            Some("Cargo.toml") | Some("rust-toolchain.toml")
        );
    };

    GATEWAY_KEYS.iter().any(|key| value.contains_key(*key))
}

fn describe(path: &Path, scope: Scope) -> Instance {
    let config = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let name = config::instance_name(&config);

    let (summary, admin, loaded, config_error) = match config::load(&config) {
        Ok(cfg) => (Some(summarize(&cfg)), admin_link(&cfg), Some(std::sync::Arc::new(cfg)), None),
        Err(e) => (None, None, None, Some(e.to_string())),
    };

    Instance {
        name,
        config,
        scope,
        status: None,
        live: None,
        summary,
        admin,
        loaded,
        config_error,
        busy: None,
        message: None,
    }
}

/// One-line orientation for a row: which ports this instance occupies.
///
/// Worth showing even though the service manager does not care — two configs in
/// one folder claiming the same port is a mistake that is otherwise only
/// visible as a start failure.
fn summarize(cfg: &Config) -> String {
    let mut parts = Vec::new();

    match cfg.frontend.mode {
        config::FrontendMode::Dimse | config::FrontendMode::Both => {
            parts.push(format!(
                "DIMSE {} :{}",
                cfg.frontend.scp.ae_title, cfg.frontend.scp.port
            ));
        }
        config::FrontendMode::DicomWeb => {}
    }

    if let Some(dw) = &cfg.frontend.dicomweb
        && cfg.frontend.mode != config::FrontendMode::Dimse
    {
        parts.push(format!("Web {}{}", dw.bind_addr, dw.path));
    }

    parts.push(match cfg.backend.mode {
        config::BackendMode::Archive => "archive".to_string(),
        config::BackendMode::Dimse => "→ DIMSE".to_string(),
        config::BackendMode::DicomWeb => "→ DICOMweb".to_string(),
    });

    parts.join(" · ")
}

/// The browser UI this instance offers, if any.
///
/// `None` covers both "switched off" and "the bind address does not parse":
/// neither yields something a browser could usefully be pointed at.
fn admin_link(cfg: &Config) -> Option<AdminLink> {
    Some(AdminLink {
        url: cfg.admin.browse_url()?,
        refusal: cfg.admin.listen_refusal(),
    })
}

/// Instances that would fight over the same TCP port.
///
/// Reported before install rather than discovered afterwards as a mysterious
/// "address already in use" in one service's log. Uses the gateway's own list
/// of what a configuration binds and its own collision rule, so the banner and
/// the New-instance wizard can never disagree about what clashes.
pub fn port_conflicts(instances: &[Instance]) -> Vec<(u16, Vec<String>)> {
    use std::collections::BTreeMap;

    let claims: Vec<(&str, config::Listener)> = instances
        .iter()
        .filter_map(|i| i.loaded.as_ref().map(|cfg| (i.name.as_str(), cfg)))
        .flat_map(|(name, cfg)| config::claimed_listeners(cfg).into_iter().map(move |l| (name, l)))
        .collect();

    let mut by_port: BTreeMap<u16, Vec<String>> = BTreeMap::new();
    for (i, (name, first)) in claims.iter().enumerate() {
        for (other, second) in &claims[i + 1..] {
            if name != other && first.collides_with(second) {
                let names = by_port.entry(first.port).or_default();
                for n in [*name, *other] {
                    if !names.iter().any(|x| x == n) {
                        names.push(n.to_string());
                    }
                }
            }
        }
    }
    by_port.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A configuration that passes `config::load`, which validates.
    ///
    /// A half-written config is reported as a config error and claims no ports
    /// at all — correct, but it means a fixture missing its backend never
    /// reaches the code under test here.
    fn gateway(admin: &str) -> String {
        format!(
            "[frontend]\nmode = \"dimse\"\n\n\
             [backend]\nmode = \"archive\"\n\n\
             [archive]\ndir = \"./data\"\n\n{admin}"
        )
    }

    fn write(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write fixture");
        path
    }

    #[test]
    fn unrelated_toml_files_are_not_instances() {
        let dir = tempfile::tempdir().expect("tempdir");

        // Both parse into a perfectly valid default `Config`, which is exactly
        // why extension-based discovery showed them as gateway instances.
        let cargo = write(
            dir.path(),
            "Cargo.toml",
            "[package]\nname = \"x\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n",
        );
        let toolchain = write(
            dir.path(),
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.96\"\n",
        );

        assert!(!looks_like_gateway_config(&cargo));
        assert!(!looks_like_gateway_config(&toolchain));
    }

    #[test]
    fn gateway_configs_are_recognised() {
        let dir = tempfile::tempdir().expect("tempdir");

        let full = write(
            dir.path(),
            "gateway.toml",
            "[frontend]\nmode = \"both\"\n\n[backend]\nmode = \"archive\"\n",
        );
        let minimal = write(dir.path(), "archive.toml", "[archive]\ndir = \"./data\"\n");
        let log_only = write(dir.path(), "tiny.toml", "[log]\nlevel = \"debug\"\n");

        assert!(looks_like_gateway_config(&full));
        assert!(looks_like_gateway_config(&minimal));
        assert!(looks_like_gateway_config(&log_only));
    }

    #[test]
    fn a_broken_config_is_kept_so_the_error_is_visible() {
        let dir = tempfile::tempdir().expect("tempdir");
        let broken = write(dir.path(), "gateway.toml", "[frontend\nmode = broken");
        assert!(looks_like_gateway_config(&broken));
    }

    #[test]
    fn scan_skips_unrelated_files_but_finds_configs() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "Cargo.toml", "[package]\nname = \"x\"\n");
        write(dir.path(), "gateway.toml", "[frontend]\nmode = \"dimse\"\n");
        write(dir.path(), "notes.txt", "not toml at all");

        let (instances, error) = scan(dir.path(), Scope::User);
        assert!(error.is_none(), "unexpected scan error: {error:?}");
        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].name, "gateway");
    }

    #[test]
    fn two_instances_sharing_the_admin_port_are_reported() {
        // The whole point of the tray seeing every config at once: an embedded
        // admin UI can only ever check its own port, and the default is the
        // same in every file, so this collision is invisible from inside an
        // instance.
        let dir = tempfile::tempdir().expect("tempdir");
        let body = gateway("[admin]\nenabled = true\n");
        write(dir.path(), "gateway.toml", &body);
        write(dir.path(), "archive.toml", &body);

        let (instances, _) = scan(dir.path(), Scope::User);
        let conflicts = port_conflicts(&instances);

        let (port, names) = conflicts
            .iter()
            .find(|(p, _)| *p == 8443)
            .expect("the shared admin port should be reported");
        assert_eq!(*port, 8443);
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn a_disabled_admin_ui_claims_no_port() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Both name the same admin port, but neither switches the UI on, so
        // neither actually binds it.
        let body = gateway("[admin]\nbind_addr = \"127.0.0.1:8443\"\n");
        write(dir.path(), "gateway.toml", &body);
        write(dir.path(), "archive.toml", &body);

        let (instances, _) = scan(dir.path(), Scope::User);
        assert!(
            !port_conflicts(&instances).iter().any(|(p, _)| *p == 8443),
            "a UI that is switched off binds nothing"
        );
    }

    #[test]
    fn moving_one_admin_port_resolves_the_conflict() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "gateway.toml", &gateway("[admin]\nenabled = true\n"));
        write(
            dir.path(),
            "archive.toml",
            &gateway("[admin]\nenabled = true\nbind_addr = \"127.0.0.1:8444\"\n"),
        );

        let (instances, _) = scan(dir.path(), Scope::User);
        // Both still claim the default DIMSE port; only the admin one moved.
        assert!(
            !port_conflicts(&instances).iter().any(|(p, _)| *p == 8443),
            "the admin ports no longer overlap"
        );
    }

    #[test]
    fn an_archive_browser_clash_is_reported() {
        // The tray's own port list used to miss the archive browser, so two
        // instances with it switched on looked fine until the second failed
        // to start.
        let dir = tempfile::tempdir().expect("tempdir");
        let body = |scp: u16| {
            format!(
                "[frontend]\nmode = \"dimse\"\n\n[frontend.scp]\nport = {scp}\n\n\
                 [backend]\nmode = \"archive\"\n\n[archive]\ndir = \"./data-{scp}\"\nbrowser = true\n"
            )
        };
        write(dir.path(), "a.toml", &body(11112));
        write(dir.path(), "b.toml", &body(11113));

        let (instances, _) = scan(dir.path(), Scope::User);
        let conflicts = port_conflicts(&instances);
        assert_eq!(conflicts.len(), 1, "only the browser port clashes: {conflicts:?}");
        assert_eq!(conflicts[0].0, 8090);
    }

    #[test]
    fn different_named_hosts_on_one_port_do_not_clash() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "a.toml", &gateway("[admin]\nenabled = true\nbind_addr = \"127.0.0.1:8443\"\n").replace("[frontend]\nmode = \"dimse\"", "[frontend]\nmode = \"dimse\"\n[frontend.scp]\nport = 11112"));
        write(dir.path(), "b.toml", &gateway("[admin]\nenabled = true\nbind_addr = \"127.0.0.2:8443\"\n").replace("[frontend]\nmode = \"dimse\"", "[frontend]\nmode = \"dimse\"\n[frontend.scp]\nport = 11113"));

        let (instances, _) = scan(dir.path(), Scope::User);
        assert!(port_conflicts(&instances).is_empty());
    }

    #[test]
    fn an_instance_offers_its_ui_link_only_when_it_is_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "on.toml",
            &gateway("[admin]\nenabled = true\nbind_addr = \"127.0.0.1:8443\"\n"),
        );
        write(dir.path(), "off.toml", &gateway(""));

        let (instances, _) = scan(dir.path(), Scope::User);
        let on = instances.iter().find(|i| i.name == "on").expect("on");
        let off = instances.iter().find(|i| i.name == "off").expect("off");

        let link = on.admin.as_ref().expect("an enabled UI offers a link");
        assert_eq!(link.url, "http://127.0.0.1:8443/");
        assert!(link.refusal.is_none(), "loopback needs no TLS");
        assert!(off.admin.is_none());
    }

    #[test]
    fn a_wildcard_bind_is_browsable_at_loopback_but_still_needs_tls() {
        // Two different questions about the same address: `0.0.0.0` is not a
        // useful thing to *browse*, so the link rewrites it to loopback — but
        // it does reach the LAN, so the listener still demands TLS. Getting
        // only the first half right would offer a tidy link to a UI that never
        // comes up.
        let dir = tempfile::tempdir().expect("tempdir");
        write(
            dir.path(),
            "gateway.toml",
            &gateway("[admin]\nenabled = true\nbind_addr = \"0.0.0.0:8443\"\n"),
        );

        let (instances, _) = scan(dir.path(), Scope::User);
        let link = instances[0].admin.as_ref().expect("link");
        assert_eq!(link.url, "http://127.0.0.1:8443/");
        assert!(link.refusal.is_some(), "a wildcard bind reaches the network");
    }

    #[test]
    fn a_ui_that_will_refuse_to_start_says_so_on_the_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Reachable from the LAN but with no TLS and no account: the listener
        // refuses at startup, and without this the tray would offer a button
        // that opens a browser onto nothing.
        write(
            dir.path(),
            "gateway.toml",
            &gateway("[admin]\nenabled = true\nbind_addr = \"10.0.0.5:8443\"\n"),
        );

        let (instances, _) = scan(dir.path(), Scope::User);
        let link = instances[0].admin.as_ref().expect("link");
        assert!(link.refusal.as_deref().unwrap_or_default().contains("TLS"));
    }

    #[test]
    fn a_folder_with_no_configs_reports_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        write(dir.path(), "Cargo.toml", "[package]\nname = \"x\"\n");

        let (instances, error) = scan(dir.path(), Scope::User);
        assert!(instances.is_empty());
        assert!(error.expect("expected an error").contains("No gateway configurations"));
    }
}
