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
use std::path::Path;
use eframe::egui;
use super::models::*;
use dicom_gateway::config_edit::apply_dns_san_fallback;
use dicom_gateway::pki::CertDetails;
use dicom_gateway::probe::cert::persist_trusted_ca;

impl ConfigApp {
    pub(super) fn show_cert_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.cert_dialog.is_some();
        let mut action: Option<(FrontendTlsTarget, CertDetails)> = None;

        if let Some(dialog) = self.cert_dialog.as_mut() {
            let mut clicked_generate = false;
            let mut clicked_cancel = false;
            egui::Window::new("Create self-signed certificate")
                .collapsible(false)
                .resizable(true)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Certificate subject fields");
                    ui.separator();
                    egui::Grid::new("cert_subject_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Common Name (CN)");
                            ui.text_edit_singleline(&mut dialog.details.common_name);
                            ui.end_row();
                            ui.label("Organization (O)");
                            ui.text_edit_singleline(&mut dialog.details.organization);
                            ui.end_row();
                            ui.label("Org Unit (OU)");
                            ui.text_edit_singleline(&mut dialog.details.organizational_unit);
                            ui.end_row();
                            ui.label("Country (C)");
                            ui.text_edit_singleline(&mut dialog.details.country);
                            ui.end_row();
                            ui.label("State/Province (ST)");
                            ui.text_edit_singleline(&mut dialog.details.state_or_province);
                            ui.end_row();
                            ui.label("Locality (L)");
                            ui.text_edit_singleline(&mut dialog.details.locality);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.label("Subject Alternative Names (comma-separated)");
                    egui::Grid::new("cert_san_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("DNS SANs");
                            ui.text_edit_singleline(&mut dialog.details.san_dns_csv);
                            ui.end_row();
                            ui.label("IP SANs");
                            ui.text_edit_singleline(&mut dialog.details.san_ip_csv);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.label("Validity (YYYY-MM-DD)");
                    egui::Grid::new("cert_validity_grid")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Valid from");
                            ui.text_edit_singleline(&mut dialog.details.valid_from_ymd);
                            ui.end_row();
                            ui.label("Valid to");
                            ui.text_edit_singleline(&mut dialog.details.valid_to_ymd);
                            ui.end_row();
                        });

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Generate").clicked() {
                            clicked_generate = true;
                        }
                        if ui.button("Cancel").clicked() {
                            clicked_cancel = true;
                        }
                    });
                });

            if clicked_generate {
                action = Some((dialog.target, dialog.details.clone()));
                open = false;
            }
            if clicked_cancel {
                open = false;
            }
        }

        if !open {
            self.cert_dialog = None;
        }
        if let Some((target, details)) = action {
            self.generate_self_signed_frontend_tls(target, &details);
        }
    }

    pub(super) fn show_token_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.token_dialog.as_ref() else { return };
        let ae_title = dialog.ae_title.clone();
        let token = dialog.token.clone();
        let mut close = false;

        egui::Window::new(format!("Token for {ae_title}"))
            .collapsible(false)
            .resizable(false)
            .default_width(600.0)
            .show(ctx, |ui| {
                ui.colored_label(
                    egui::Color32::DARK_RED,
                    "This token will not be shown again. Save your config to persist the hash.",
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut token.as_str())
                        .font(egui::TextStyle::Monospace)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("Copy to clipboard").clicked() {
                        ui.ctx().copy_text(token.clone());
                    }
                    if ui.button("Close").clicked() {
                        close = true;
                    }
                });
            });

        if close {
            self.token_dialog = None;
        }
    }

    pub(super) fn show_backend_cert_prompt_dialog(&mut self, ctx: &egui::Context) {
        let mut open = self.backend_cert_prompt.is_some();
        let mut trust_clicked = false;
        let mut cancel_clicked = false;

        if let Some(prompt) = self.backend_cert_prompt.as_ref() {
            egui::Window::new(prompt.title.as_str())
                .collapsible(false)
                .resizable(true)
                .default_width(680.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.colored_label(
                        egui::Color32::DARK_RED,
                        "TLS connection failed and no CA certificate is configured.",
                    );
                    ui.label("Review the server certificate and choose whether to trust it.");
                    ui.separator();
                    ui.label(format!("Connection target: {}:{}", prompt.cert.host, prompt.cert.port));
                    ui.label(format!("Subject: {}", prompt.cert.subject));
                    ui.label(format!("Issuer: {}", prompt.cert.issuer));
                    ui.label(format!("Serial: {}", prompt.cert.serial));
                    ui.label(format!("Valid from: {}", prompt.cert.not_before));
                    ui.label(format!("Valid to: {}", prompt.cert.not_after));
                    if !prompt.cert.sans.is_empty() {
                        ui.label(format!("SANs: {}", prompt.cert.sans.join(", ")));
                    }
                    ui.add_space(4.0);
                    ui.collapsing("Echo failure details", |ui| {
                        ui.label(&prompt.error);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Trust & retry").clicked() {
                            trust_clicked = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                    });
                });
        }

        if trust_clicked {
            if let Some(prompt) = self.backend_cert_prompt.take() {
                match persist_trusted_ca(
                    self.config_path.parent().unwrap_or_else(|| Path::new(".")),
                    prompt.target,
                    &prompt.cert.chain_der,
                ) {
                    Ok(path) => {
                        match prompt.target {
                            BackendTlsTarget::Dimse => {
                                self.draft.dimse_client.tls_ca_cert = path.display().to_string();
                                self.draft.dimse_client.use_tls = true;
                                if self.draft.dimse_client.tls_server_name.trim().is_empty() {
                                    self.draft.dimse_client.tls_server_name = prompt.cert.server_name_hint.clone();
                                }
                                self.run_dimse_echo();
                            }
                            BackendTlsTarget::DicomWeb => {
                                self.draft.dw_backend.tls_ca_cert = path.display().to_string();
                                self.draft.dw_backend.use_tls = true;
                                if self.draft.dw_backend.tls_server_name.trim().is_empty() {
                                    self.draft.dw_backend.tls_server_name = prompt.cert.server_name_hint.clone();
                                }
                                if let Ok(Some(rewritten_endpoint)) = apply_dns_san_fallback(
                                    &self.draft.dw_backend.endpoint,
                                    &prompt.cert.sans,
                                ) {
                                    self.draft.dw_backend.endpoint = rewritten_endpoint;
                                }
                                self.run_dicomweb_echo();
                            }
                            BackendTlsTarget::FhirEndpoint => {
                                self.draft.fhir.tls_ca_cert = path.display().to_string();
                                self.run_fhir_echo();
                            }
                            BackendTlsTarget::FhirOAuth => {
                                self.draft.fhir.oauth_tls_ca_cert = path.display().to_string();
                                self.run_fhir_oauth_echo();
                            }
                        }
                        self.status = format!("Trusted server certificate: {}", path.display());
                        self.status_error = false;
                    }
                    Err(e) => {
                        self.status = format!("Failed to trust certificate: {e}");
                        self.status_error = true;
                    }
                }
            }
            return;
        }

        if cancel_clicked || !open {
            self.backend_cert_prompt = None;
        }
    }
}
