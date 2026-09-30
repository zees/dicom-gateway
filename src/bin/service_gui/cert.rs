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
//! Certificates for an instance's listeners: self-signed, or — for the
//! frontend — issued by the instance's gateway CA (plan 31).
//!
//! Lives in the tray rather than the browser UI because it has to work while
//! the instance is stopped: the admin listener's own certificate must exist
//! before there is any browser UI to generate it from. The gateway CA is a
//! file beside the configuration, so issuing from it needs no running
//! instance either.

use std::{
    net::IpAddr,
    path::{Path, PathBuf},
};

use dicom_gateway::{
    config_edit::{draft::ConfigDraft, extract_host_from_bind_addr, merge_csv_values, onboard},
    pki::{self, CertDetails, GatewayCa, PkiPaths},
};
use eframe::egui;

/// Which listener the certificate is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CertTarget {
    /// The DIMSE and DICOMweb listeners, which share one pair.
    Frontend,
    /// The browser admin UI.
    Admin,
}

impl CertTarget {
    fn slug(self) -> &'static str {
        match self {
            CertTarget::Frontend => "frontend",
            CertTarget::Admin => "admin",
        }
    }

    fn title(self) -> &'static str {
        match self {
            CertTarget::Frontend => "frontend listeners",
            CertTarget::Admin => "admin UI",
        }
    }
}

/// An open "create certificate" dialog.
pub struct CertDialog {
    pub instance: String,
    config: PathBuf,
    target: CertTarget,
    details: CertDetails,
    /// Frontend only: which listeners switch to TLS with the new pair.
    use_dimse: bool,
    use_dicomweb: bool,
    dimse_active: bool,
    dicomweb_active: bool,
    /// Frontend only: sign with the gateway CA rather than self-sign. Clients
    /// onboarded on the Clients page then trust `ca.pem` alone, and renewing
    /// this certificate needs no new client material.
    from_ca: bool,
    /// Where the gateway CA lives, whether or not it exists yet.
    pki: PkiPaths,
    /// Set once Generate found files already there, until the operator
    /// confirms replacing them.
    confirm_replace: bool,
}

/// What the dialog asks the app to do after a frame.
pub enum Outcome {
    Close,
    Done(Result<String, String>),
}

/// Open the dialog for one instance, prefilled from its configuration.
pub fn open(instance: &str, config: &Path, target: CertTarget) -> Result<CertDialog, String> {
    let draft = ConfigDraft::read(config).map_err(|e| format!("{e:#}"))?;
    let pki = PkiPaths::of(config, &dicom_gateway::config::parse_file(config).map_err(|e| format!("{e:#}"))?.pki);

    let dimse_active = draft.frontend.mode == 0 || draft.frontend.mode == 2;
    let dicomweb_active = draft.frontend.mode == 1 || draft.frontend.mode == 2;

    let hosts: Vec<String> = match target {
        CertTarget::Frontend => {
            let mut hosts = Vec::new();
            if dimse_active {
                hosts.push(draft.scp.host.trim().to_string());
            }
            if dicomweb_active {
                hosts.extend(extract_host_from_bind_addr(&draft.frontend.bind_addr));
            }
            hosts
        }
        CertTarget::Admin => extract_host_from_bind_addr(&draft.admin.bind_addr)
            .into_iter()
            .collect(),
    };

    let today = chrono::Local::now().date_naive();
    let mut details = CertDetails {
        common_name: format!("{instance}-{}", target.slug()),
        organization: "dicom-gateway".to_string(),
        san_dns_csv: "localhost".to_string(),
        san_ip_csv: "127.0.0.1,::1".to_string(),
        valid_from_ymd: today.format("%Y-%m-%d").to_string(),
        valid_to_ymd: today
            .checked_add_months(chrono::Months::new(120))
            .unwrap_or(today)
            .format("%Y-%m-%d")
            .to_string(),
        ..Default::default()
    };
    // A wildcard bind says nothing about the name clients will use.
    for host in hosts {
        let host = host.trim();
        if host.is_empty() || host == "0.0.0.0" || host == "::" {
            continue;
        }
        if host.parse::<IpAddr>().is_ok() {
            details.san_ip_csv = merge_csv_values(&details.san_ip_csv, host);
        } else {
            details.san_dns_csv = merge_csv_values(&details.san_dns_csv, host);
        }
    }

    // Keep the listeners that already use TLS; with none, offer every one that
    // is active, since that is what generating a frontend pair is for.
    let any_on = draft.frontend.tls_dimse_enabled || draft.frontend.tls_dicomweb_enabled;
    Ok(CertDialog {
        instance: instance.to_string(),
        config: config.to_path_buf(),
        target,
        details,
        use_dimse: dimse_active && (draft.frontend.tls_dimse_enabled || !any_on),
        use_dicomweb: dicomweb_active && (draft.frontend.tls_dicomweb_enabled || !any_on),
        dimse_active,
        dicomweb_active,
        // Once there is a gateway CA, issuing from it is the better default:
        // onboarded clients already trust it.
        from_ca: target == CertTarget::Frontend && pki.ca_cert.exists(),
        pki,
        confirm_replace: false,
    })
}

/// The file names the pair is written to: beside the configuration when
/// self-signed, in the instance's PKI folder when the gateway CA issues it —
/// the same files the Clients page's "Issue server certificate" writes.
/// Each as (path, what the configuration records).
fn file_names(dialog: &CertDialog) -> ((PathBuf, String), (PathBuf, String)) {
    if dialog.from_ca && dialog.target == CertTarget::Frontend {
        let cert = dialog.pki.dir.join("server.pem");
        let key = dialog.pki.dir.join("server.key");
        let cert_rel = onboard::relative(&dialog.config, &cert);
        let key_rel = onboard::relative(&dialog.config, &key);
        return ((cert, cert_rel), (key, key_rel));
    }
    let dir = config_dir(&dialog.config);
    let stem = format!("{}-{}-selfsigned", dialog.instance, dialog.target.slug());
    let (cert, key) = (format!("{stem}-cert.pem"), format!("{stem}-key.pem"));
    ((dir.join(&cert), cert), (dir.join(&key), key))
}

fn config_dir(config: &Path) -> PathBuf {
    config
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Draw the dialog. Returns what the app should do once the frame is over.
pub fn show(ctx: &egui::Context, dialog: &mut CertDialog) -> Option<Outcome> {
    let mut open = true;
    let mut outcome = None;

    egui::Window::new(format!(
        "Certificate for {} — {}",
        dialog.instance,
        dialog.target.title()
    ))
    .collapsible(false)
    .resizable(true)
    .open(&mut open)
    .show(ctx, |ui| {
        egui::Grid::new("cert_subject_grid")
            .num_columns(2)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                let d = &mut dialog.details;
                for (label, value) in [
                    ("Common Name (CN)", &mut d.common_name),
                    ("Organization (O)", &mut d.organization),
                    ("Org Unit (OU)", &mut d.organizational_unit),
                    ("Country (C)", &mut d.country),
                    ("State/Province (ST)", &mut d.state_or_province),
                    ("Locality (L)", &mut d.locality),
                    ("DNS names (comma-separated)", &mut d.san_dns_csv),
                    ("IP addresses (comma-separated)", &mut d.san_ip_csv),
                    ("Valid from (YYYY-MM-DD)", &mut d.valid_from_ymd),
                    ("Valid to (YYYY-MM-DD)", &mut d.valid_to_ymd),
                ] {
                    ui.label(label);
                    ui.text_edit_singleline(value);
                    ui.end_row();
                }
            });

        if dialog.target == CertTarget::Frontend {
            ui.add_space(6.0);
            ui.label("Use it for");
            ui.add_enabled(dialog.dimse_active, egui::Checkbox::new(&mut dialog.use_dimse, "DIMSE listener (DICOM-TLS)"));
            ui.add_enabled(dialog.dicomweb_active, egui::Checkbox::new(&mut dialog.use_dicomweb, "DICOMweb listener (HTTPS)"));
            ui.add_space(6.0);
            if ui
                .checkbox(&mut dialog.from_ca, "Issue from the gateway CA")
                .changed()
            {
                dialog.confirm_replace = false;
            }
            let hint = if dialog.pki.ca_cert.exists() {
                "Clients onboarded in the admin UI trust ca.pem and need nothing new for this certificate."
            } else {
                "Creates the gateway CA first; it then also issues client certificates in the admin UI."
            };
            ui.label(egui::RichText::new(hint).weak());
        }

        let ((cert_path, cert), (key_path, key)) = file_names(dialog);
        ui.add_space(6.0);
        let place = if dialog.from_ca && dialog.target == CertTarget::Frontend {
            "into the instance's PKI folder"
        } else {
            "next to the configuration"
        };
        ui.label(egui::RichText::new(format!("Writes {cert} and {key} {place}.")).weak());

        ui.add_space(8.0);
        if dialog.confirm_replace {
            ui.colored_label(
                egui::Color32::from_rgb(200, 120, 60),
                "These files already exist. Replace them?",
            );
        }
        ui.horizontal(|ui| {
            let label = if dialog.confirm_replace { "Replace" } else { "Generate" };
            if ui.button(label).clicked() {
                let exists = cert_path.exists() || key_path.exists();
                if exists && !dialog.confirm_replace {
                    dialog.confirm_replace = true;
                } else {
                    outcome = Some(Outcome::Done(generate(dialog)));
                }
            }
            if ui.button("Cancel").clicked() {
                outcome = Some(Outcome::Close);
            }
        });
    });

    if !open {
        outcome = Some(Outcome::Close);
    }
    outcome
}

/// Write the pair and point the configuration at it.
///
/// The files go first, because saving checks the configuration and that check
/// reads them. If the save is refused, whatever was there before is put back,
/// so a failed attempt leaves the folder as it found it.
fn generate(dialog: &CertDialog) -> Result<String, String> {
    let from_ca = dialog.from_ca && dialog.target == CertTarget::Frontend;
    let (cert_pem, key_pem) = if from_ca {
        let (ca, _) = GatewayCa::ensure(&dialog.pki, &dialog.instance)?;
        ca.issue_server(&dialog.details)?
    } else {
        pki::self_signed(&dialog.details)?
    };

    let ((cert_path, cert_name), (key_path, key_name)) = file_names(dialog);
    if let Some(dir) = cert_path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let previous = [
        (cert_path.clone(), std::fs::read(&cert_path).ok()),
        (key_path.clone(), std::fs::read(&key_path).ok()),
    ];
    let restore = || {
        for (path, old) in &previous {
            let _ = match old {
                Some(bytes) => std::fs::write(path, bytes),
                None => std::fs::remove_file(path),
            };
        }
    };

    let written = std::fs::write(&cert_path, cert_pem)
        .map_err(|e| format!("cannot write {}: {e}", cert_path.display()))
        .and_then(|()| write_key(&key_path, &key_pem));
    if let Err(e) = written {
        restore();
        return Err(e);
    }

    let saved = ConfigDraft::read(&dialog.config).and_then(|mut draft| {
        // Relative to the configuration, which is how the gateway resolves
        // them.
        match dialog.target {
            CertTarget::Frontend => {
                draft.frontend.tls_cert = cert_name.clone();
                draft.frontend.tls_key = key_name.clone();
                if dialog.dimse_active {
                    draft.frontend.tls_dimse_enabled = dialog.use_dimse;
                }
                if dialog.dicomweb_active {
                    draft.frontend.tls_dicomweb_enabled = dialog.use_dicomweb;
                }
            }
            CertTarget::Admin => {
                draft.admin.tls_cert = cert_name.clone();
                draft.admin.tls_key = key_name.clone();
            }
        }
        draft.write_checked(&dialog.config)
    });
    if let Err(e) = saved {
        restore();
        return Err(format!("configuration not changed: {e:#}"));
    }

    // Linux restarts a running instance on a config change; Windows has no
    // watcher for that yet (plan 27).
    let pickup = if cfg!(windows) {
        " Restart the instance to use it."
    } else {
        ""
    };
    let issuer = if from_ca { ", issued by the gateway CA" } else { "" };
    Ok(format!("Created {cert_name} and {key_name}{issuer}.{pickup}"))
}

/// The key is the one secret here, so on unix it is readable by its owner only.
fn write_key(path: &Path, pem: &str) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let _ = std::fs::remove_file(path);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut f| f.write_all(pem.as_bytes()))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    std::fs::write(path, pem).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
[frontend]
mode = "dicom_web"

[frontend.dicomweb]
bind_addr = "192.168.1.20:8080"

[backend]
mode = "archive"

[archive]
dir = "archive"
"#;

    fn folder_with_config() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gw.toml");
        std::fs::write(&config, CONFIG).unwrap();
        (dir, config)
    }

    #[test]
    fn the_dialog_is_prefilled_from_the_bind_address() {
        let (_dir, config) = folder_with_config();
        let dialog = open("gw", &config, CertTarget::Frontend).unwrap();

        assert_eq!(dialog.details.common_name, "gw-frontend");
        assert!(dialog.details.san_ip_csv.contains("192.168.1.20"));
        assert!(dialog.use_dicomweb && !dialog.use_dimse);
    }

    #[test]
    fn a_frontend_pair_is_written_and_configured() {
        let (dir, config) = folder_with_config();
        let dialog = open("gw", &config, CertTarget::Frontend).unwrap();

        let message = generate(&dialog).unwrap();
        assert!(message.contains("gw-frontend-selfsigned-cert.pem"), "{message}");
        assert!(dir.path().join("gw-frontend-selfsigned-key.pem").is_file());

        let text = std::fs::read_to_string(&config).unwrap();
        assert!(text.contains("gw-frontend-selfsigned-cert.pem"), "{text}");
        let draft = ConfigDraft::read(&config).unwrap();
        assert!(draft.frontend.tls_dicomweb_enabled);
    }

    #[test]
    fn a_frontend_certificate_can_be_issued_from_the_gateway_ca() {
        let (dir, config) = folder_with_config();
        let mut dialog = open("gw", &config, CertTarget::Frontend).unwrap();
        assert!(!dialog.from_ca, "no CA yet, so self-signed by default");
        dialog.from_ca = true;

        let message = generate(&dialog).unwrap();
        assert!(message.contains("issued by the gateway CA"), "{message}");
        let ca = GatewayCa::load(&dialog.pki).unwrap().expect("created");
        let chain = std::fs::read_to_string(dir.path().join("pki/gw/server.pem")).unwrap();
        assert!(chain.ends_with(ca.cert_pem()), "the chain ends in the CA");
        assert!(std::fs::read_to_string(&config).unwrap().contains("pki/gw/server.pem"));

        // With a CA present, the next dialog offers it by default.
        assert!(open("gw", &config, CertTarget::Frontend).unwrap().from_ca);
    }

    /// A refused save must not leave half the change behind.
    #[test]
    fn a_refused_save_restores_the_old_files() {
        let (dir, config) = folder_with_config();
        let dialog = open("gw", &config, CertTarget::Frontend).unwrap();
        let cert = dir.path().join("gw-frontend-selfsigned-cert.pem");
        std::fs::write(&cert, "old").unwrap();

        // Break the file after the dialog has read it.
        std::fs::write(&config, "this is = = not toml").unwrap();
        assert!(generate(&dialog).is_err());

        assert_eq!(std::fs::read_to_string(&cert).unwrap(), "old");
        assert!(!dir.path().join("gw-frontend-selfsigned-key.pem").exists());
    }
}
