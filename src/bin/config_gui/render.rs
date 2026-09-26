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
use eframe::egui;
use super::models::*;
use super::components::{show_archive, show_allowed_callers, show_auth_panel, show_dw_backend, show_dimse_client};
use super::utils::elastic_hint;

impl eframe::App for ConfigApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // ── Startup file selection screen ─────────────────────────────────────
        if let Some(files) = self.startup_files.take() {
            let mut chosen: Option<std::path::PathBuf> = None;
            egui::CentralPanel::default().show(ui, |ui| {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.heading("Select configuration file");
                    ui.add_space(16.0);
                    ui.label("Multiple TOML files found in the current directory:");
                    ui.add_space(12.0);
                    for path in &files {
                        let label = path.display().to_string();
                        if ui.button(egui::RichText::new(&label).monospace().size(14.0)).clicked() {
                            chosen = Some(path.clone());
                        }
                    }
                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(8.0);
                    if ui.button("Browse…").clicked()
                        && let Some(p) = rfd::FileDialog::new().add_filter("TOML", &["toml"]).pick_file() {
                            chosen = Some(p);
                        }
                });
            });
            if let Some(path) = chosen {
                self.config_path = path;
                self.startup_files = None;
                self.reload();
            } else {
                self.startup_files = Some(files);
            }
            return;
        }

        let ctx = ui.ctx().clone();
        // ── Top bar: file path ────────────────────────────────────────────────
        egui::Panel::top("top_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Config file:");
                ui.monospace(self.config_path.display().to_string());
                if ui.button("Open…").clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("TOML", &["toml"])
                        .pick_file()
                    {
                        self.config_path = path;
                        self.reload();
                    }
            });
        });

        // ── Bottom bar: save / reload / status ────────────────────────────────
        egui::Panel::bottom("bottom_bar").show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("💾  Save").clicked() { self.save(); }
                ui.separator();
                if ui.button("↺  Reload").clicked() { self.reload(); }
                ui.separator();
                if !self.status.is_empty() {
                    let color = if self.status_error { egui::Color32::RED } else { egui::Color32::GREEN };
                    ui.colored_label(color, &self.status);
                }
            });
        });

        // ── Admin UI: full-width strip, collapsed until wanted ────────────────
        //
        // Its port is the one setting that has to be decided against the *other*
        // instances in the folder, which is why the tray reports collisions and
        // why this is worth editing here rather than only by hand.
        egui::Panel::bottom("admin_panel").show(ui, |ui| {
            egui::CollapsingHeader::new("Browser admin UI").show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.draft.admin.enabled, "Serve it");
                    ui.separator();
                    ui.label("Bind");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.admin.bind_addr)
                            .desired_width(160.0)
                            .hint_text("127.0.0.1:8443"),
                    )
                    .on_hover_text(
                        "Each instance needs its own port. Loopback keeps it on this \
                         machine; any other address puts it on the network and then \
                         needs TLS and an account.",
                    );
                    ui.separator();
                    ui.label("Cert");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.admin.tls_cert)
                            .desired_width(140.0),
                    );
                    if ui.small_button("…").clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_file()
                    {
                        self.draft.admin.tls_cert = p.display().to_string();
                    }
                    ui.label("Key");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.admin.tls_key)
                            .desired_width(140.0),
                    );
                    if ui.small_button("…").clicked()
                        && let Some(p) = rfd::FileDialog::new().pick_file()
                    {
                        self.draft.admin.tls_key = p.display().to_string();
                    }
                });

                ui.horizontal(|ui| {
                    // Accounts are not editable here on purpose: a password has
                    // to be hashed, and a text field would invite putting a
                    // plaintext one in the file.
                    ui.label(
                        egui::RichText::new(match self.draft.admin.accounts {
                            0 => "No accounts".to_string(),
                            1 => "1 account".to_string(),
                            n => format!("{n} accounts"),
                        })
                        .weak(),
                    );
                    ui.label(
                        egui::RichText::new("· add one with: dicom-gateway admin passwd <name>")
                            .weak(),
                    );
                });

                for warning in validate::admin_warnings(
                    &self.draft.admin,
                    self.draft.admin.accounts,
                ) {
                    ui.colored_label(egui::Color32::from_rgb(200, 120, 60), warning);
                }
            });
        });

        // ── Performance recording: what the browser UI's tab keeps ────────────
        egui::Panel::bottom("performance_panel").show(ui, |ui| {
            egui::CollapsingHeader::new("Performance recording").show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Operations the browser admin UI's Performance tab records. The \
                         change feed is off by default: clients poll it continuously.",
                    )
                    .weak(),
                );
                ui.horizontal_wrapped(|ui| {
                    for op in dicom_gateway::config::PERF_OPERATIONS {
                        let mut recorded = self.draft.performance.is_recorded(op.id);
                        if ui.checkbox(&mut recorded, op.label).changed() {
                            self.draft.performance.set_recorded(op.id, recorded);
                        }
                    }
                });
            });
        });

        // ── Log panel: full-width strip above the save bar ────────────────────
        egui::Panel::bottom("log_panel").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Logging");
                ui.separator();
                ui.label("Level");
                egui::ComboBox::from_id_salt("log_level")
                    .selected_text(LOG_LEVELS[self.draft.log.level])
                    .show_ui(ui, |ui| {
                        for (i, &l) in LOG_LEVELS.iter().enumerate() {
                            ui.selectable_value(&mut self.draft.log.level, i, l);
                        }
                    });
                ui.separator();
                ui.checkbox(&mut self.draft.log.file, "Write log file (logs/<date>_<time>_<config>.log)");
            });
        });

        // ── Left panel: Frontend ──────────────────────────────────────────────
        egui::Panel::left("frontend_panel")
            .resizable(true)
            .default_size(ctx.content_rect().width() / 2.0)
            .show(ui, |ui| {
                ui.heading("Frontend");
                ui.separator();
                egui::ScrollArea::vertical().id_salt("fe_scroll").show(ui, |ui| {
                    egui::Grid::new("fe_mode_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                        ui.label("Mode");
                        egui::ComboBox::from_id_salt("fe_mode")
                            .selected_text(FRONTEND_MODES[self.draft.frontend.mode])
                            .show_ui(ui, |ui| {
                                for (i, &m) in FRONTEND_MODES.iter().enumerate() {
                                    ui.selectable_value(&mut self.draft.frontend.mode, i, m);
                                }
                            });
                        ui.end_row();
                    });

                    // DIMSE SCP — shown when mode is dimse or both
                    if self.draft.frontend.mode == 0 || self.draft.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("DIMSE SCP listener").strong());
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.draft.frontend.tls_dimse_enabled, "Enable TLS for DIMSE frontend");
                            ui.add_enabled_ui(self.draft.frontend.tls_dimse_enabled, |ui| {
                                ui.label("Client cert auth");
                                egui::ComboBox::from_id_salt("fe_client_auth_dimse")
                                    .selected_text(FRONTEND_CLIENT_AUTH_MODES[self.draft.frontend.tls_client_auth_dimse.min(2)])
                                    .show_ui(ui, |ui| {
                                        for (i, &m) in FRONTEND_CLIENT_AUTH_MODES.iter().enumerate() {
                                            ui.selectable_value(&mut self.draft.frontend.tls_client_auth_dimse, i, m);
                                        }
                                    });
                            });
                        });
                        egui::Grid::new("scp_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                            ui.label("AE Title");
                            ui.text_edit_singleline(&mut self.draft.scp.ae_title);
                            ui.end_row();
                            ui.label("Host");
                            ui.text_edit_singleline(&mut self.draft.scp.host);
                            ui.end_row();
                            ui.label("Port");
                            ui.text_edit_singleline(&mut self.draft.scp.port);
                            ui.end_row();
                            ui.label("Max PDU length");
                            ui.text_edit_singleline(&mut self.draft.scp.max_pdu);
                            ui.end_row();
                            ui.label("Max associations");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.draft.scp.max_assoc)
                                        .desired_width(50.0),
                                );
                                ui.label("total   Per peer");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.draft.scp.max_assoc_per_peer)
                                        .desired_width(50.0)
                                        .hint_text(elastic_hint(&self.draft.scp.max_assoc)),
                                )
                                .on_hover_text(
                                    "Concurrent associations allowed from one source IP, so a busy                                      caller cannot take every slot. Blank = shared: the total                                      divided by the peers connected, so a lone caller gets all of                                      it. A number sets a fixed ceiling; 0 = no per-peer cap.",
                                );
                            });
                            ui.end_row();
                            ui.label("Idle timeout");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.draft.scp.idle_timeout_secs)
                                        .desired_width(50.0)
                                        .hint_text("300"),
                                )
                                .on_hover_text(
                                    "Close an association after this many seconds with no inbound                                      data. Only counts time spent waiting for the peer, so active                                      transfers are never cut off. 0 = no timeout.",
                                );
                                ui.label("seconds");
                            });
                            ui.end_row();
                            ui.label("Extra SOP classes");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.draft.scp.extra_sop_classes)
                                    .desired_rows(2)
                                    .hint_text("one UID per line"),
                            )
                            .on_hover_text(
                                "Private (vendor) storage SOP Class UIDs to accept on top of the \
                                 built-in set. They also decide which classes a C-GET requester \
                                 can retrieve.",
                            );
                            ui.end_row();
                            ui.label("Unknown SOP classes");
                            ui.checkbox(&mut self.draft.scp.accept_unknown_sop_classes, "Accept any")
                                .on_hover_text(
                                    "Accept every abstract syntax a peer proposes, listed or not. \
                                     Services the gateway does not implement are then refused per \
                                     request instead of at negotiation.",
                                );
                            ui.end_row();
                            ui.label("C-MOVE associations");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.draft.scp.cmove_associations)
                                    .desired_width(50.0)
                                    .hint_text("5"),
                            )
                            .on_hover_text(
                                "Parallel C-STORE associations a C-MOVE opens to its destination. \
                                 Extra associations open only while instances queue up. A move \
                                 destination may override it.",
                            );
                            ui.end_row();
                        });
                        // Allowed callers live in [archive] in the TOML but are an SCP access-control concern
                        if self.draft.backend.mode == 0 {
                            ui.add_space(4.0);
                            show_allowed_callers(ui, &mut self.draft.archive);
                        }
                    }

                    // DICOMWeb HTTP — shown when mode is dicomweb or both
                    if self.draft.frontend.mode == 1 || self.draft.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("DICOMWeb HTTP listener").strong());
                        ui.separator();
                        egui::Grid::new("fe_dw_grid").num_columns(2).spacing([8.0, 8.0]).show(ui, |ui| {
                            ui.label("Bind + path");
                            ui.horizontal(|ui| {
                                ui.text_edit_singleline(&mut self.draft.frontend.bind_addr);
                                ui.label("Path");
                                ui.text_edit_singleline(&mut self.draft.frontend.path);
                            });
                            ui.end_row();
                            ui.label("Max concurrent requests");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.draft.frontend.max_concurrent_requests,
                                    )
                                    .desired_width(50.0)
                                    .hint_text("100"),
                                )
                                .on_hover_text(
                                    "In-flight HTTP requests handled at once. Requests above the                                      cap get 503 with Retry-After instead of queueing. 0 = no cap.",
                                );
                                ui.label("total   Per client");
                                ui.add(
                                    egui::TextEdit::singleline(
                                        &mut self.draft.frontend.max_concurrent_requests_per_client,
                                    )
                                    .desired_width(50.0)
                                    .hint_text(elastic_hint(
                                        &self.draft.frontend.max_concurrent_requests,
                                    )),
                                )
                                .on_hover_text(
                                    "Concurrent requests allowed from one source IP. Blank =                                      shared: the total divided by the clients connected, so a lone                                      client gets all of it. A number sets a fixed ceiling;                                      0 = no per-client cap.",
                                );
                            });
                            ui.end_row();
                            ui.label("Public URL");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.draft.frontend.public_url)
                                    .hint_text("https://pacs.example.org/dicomweb"),
                            )
                            .on_hover_text(
                                "The URL clients reach this DICOMweb service at, mount path \
                                 included. WADO-RS metadata builds its BulkDataURIs on it; needed \
                                 behind a reverse proxy. Blank = from the request's Host.",
                            );
                            ui.end_row();
                            ui.label("CORS origins");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.draft.frontend.cors_allowed_origins)
                                    .desired_rows(2)
                                    .hint_text("http://localhost:3000"),
                            )
                            .on_hover_text(
                                "Origins of browser viewers (e.g. OHIF) allowed to call the \
                                 DICOMweb routes, one per line. Blank = no CORS headers.",
                            );
                            ui.end_row();
                        });
                    }


                    // TLS enable for HTTP frontends (DICOMWeb + FHIR share one listener)
                    if self.draft.frontend.mode == 1 || self.draft.frontend.mode == 2 {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.draft.frontend.tls_dicomweb_enabled, "Enable TLS for http frontends (DICOMweb + local FHIR)");
                            ui.add_enabled_ui(self.draft.frontend.tls_dicomweb_enabled, |ui| {
                                ui.label("Client cert auth");
                                egui::ComboBox::from_id_salt("fe_client_auth_dicomweb")
                                    .selected_text(FRONTEND_CLIENT_AUTH_MODES[self.draft.frontend.tls_client_auth_dicomweb.min(2)])
                                    .show_ui(ui, |ui| {
                                        for (i, &m) in FRONTEND_CLIENT_AUTH_MODES.iter().enumerate() {
                                            ui.selectable_value(&mut self.draft.frontend.tls_client_auth_dicomweb, i, m);
                                        }
                                    });
                            });
                        });
                    }

                    // TLS — always shown (shared between SCP and HTTP)
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("TLS settings (shared)").strong());
                    ui.separator();
                    egui::Grid::new("fe_tls_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                        ui.label("Protocol versions");
                        egui::ComboBox::from_id_salt("fe_tls_version_mode")
                            .selected_text(
                                FRONTEND_TLS_VERSION_MODE_LABELS
                                    .get(self.draft.frontend.tls_version_mode)
                                    .copied()
                                    .unwrap_or(FRONTEND_TLS_VERSION_MODE_LABELS[0]),
                            )
                            .show_ui(ui, |ui| {
                                for (i, &m) in FRONTEND_TLS_VERSION_MODE_LABELS.iter().enumerate() {
                                    ui.selectable_value(&mut self.draft.frontend.tls_version_mode, i, m);
                                }
                            });
                        ui.end_row();
                        ui.label("Cert");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut self.draft.frontend.tls_cert);
                            if ui.small_button("…").clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                    self.draft.frontend.tls_cert = p.display().to_string();
                                }
                        });
                        ui.end_row();
                        ui.label("Key");
                        ui.horizontal(|ui| {
                            ui.text_edit_singleline(&mut self.draft.frontend.tls_key);
                            if ui.small_button("…").clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                    self.draft.frontend.tls_key = p.display().to_string();
                                }
                        });
                        ui.end_row();
                        ui.label("Client CA (mTLS)");
                        ui.horizontal(|ui| {
                            ui.add(egui::TextEdit::singleline(&mut self.draft.frontend.tls_client_ca)
                                .hint_text("(CA bundle for client cert auth)"));
                            if ui.small_button("…").clicked()
                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                    self.draft.frontend.tls_client_ca = p.display().to_string();
                                }
                        });
                        ui.end_row();
                    });
                    if ui.button("Create self-signed TLS cert (DICOMWeb)").clicked() {
                        self.open_cert_dialog(FrontendTlsTarget::DicomWeb);
                    }

                    // Move destinations — only relevant for DIMSE frontend
                    if self.draft.frontend.mode == 0 || self.draft.frontend.mode == 2 {
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new("Move destinations").strong());
                        ui.separator();
                        let mut to_remove: Option<usize> = None;
                        for (i, dest) in self.draft.move_destinations.iter_mut().enumerate() {
                            ui.push_id(i, |ui| {
                                egui::Frame::group(ui.style()).show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.strong(format!("Destination {}", i + 1));
                                        if ui.small_button("X Remove").clicked() {
                                            to_remove = Some(i);
                                        }
                                    });
                                    egui::Grid::new("dest_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                                        ui.label("AE Title");
                                        ui.text_edit_singleline(&mut dest.ae_title);
                                        ui.end_row();
                                        ui.label("Host");
                                        ui.text_edit_singleline(&mut dest.host);
                                        ui.end_row();
                                        ui.label("Port");
                                        ui.text_edit_singleline(&mut dest.port);
                                        ui.end_row();
                                        ui.label("TLS server name");
                                        ui.text_edit_singleline(&mut dest.tls_server_name);
                                        ui.end_row();
                                        ui.label("TLS CA cert");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_ca_cert);
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_ca_cert = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client cert");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_client_cert);
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_client_cert = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client key");
                                        ui.horizontal(|ui| {
                                            ui.text_edit_singleline(&mut dest.tls_client_key);
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    dest.tls_client_key = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                        ui.label("C-MOVE associations");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut dest.max_associations)
                                                .desired_width(50.0)
                                                .hint_text("default"),
                                        )
                                        .on_hover_text(
                                            "Parallel C-STORE associations to this destination. \
                                             Blank uses the SCP's C-MOVE associations.",
                                        );
                                        ui.end_row();
                                    });
                                });
                            });
                            ui.add_space(4.0);
                        }
                        if let Some(i) = to_remove {
                            self.draft.move_destinations.remove(i);
                        }
                        if ui.button("+ Add destination").clicked() {
                            self.draft.move_destinations.push(MoveDestEdit::default());
                        }
                    }
                });
            });

        // ── Central panel: Backend + Move destinations + Logging ──────────────
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Backend");
            ui.separator();
            egui::ScrollArea::vertical().id_salt("be_scroll").show(ui, |ui| {
                egui::Grid::new("be_mode_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                    ui.label("Mode");
                    egui::ComboBox::from_id_salt("be_mode")
                        .selected_text(BACKEND_MODES[self.draft.backend.mode])
                        .show_ui(ui, |ui| {
                            for (i, &m) in BACKEND_MODES.iter().enumerate() {
                                ui.selectable_value(&mut self.draft.backend.mode, i, m);
                            }
                        });
                    ui.end_row();
                });

                ui.add_space(8.0);
                match self.draft.backend.mode {
                    0 => {
                        ui.label(egui::RichText::new("Archive").strong());
                        ui.separator();
                        show_archive(ui, &mut self.draft.archive);
                    }
                    1 => {
                        ui.label(egui::RichText::new("DICOMWeb").strong());
                        ui.separator();
                        if show_dw_backend(ui, &mut self.draft.dw_backend) {
                            self.run_dicomweb_echo();
                        }
                        if !self.dicomweb_echo_status.is_empty() {
                            let color = if self.dicomweb_echo_status.contains("failed") {
                                egui::Color32::RED
                            } else {
                                egui::Color32::GREEN
                            };
                            ui.colored_label(color, &self.dicomweb_echo_status);
                            if !self.dicomweb_echo_details.is_empty() {
                                egui::CollapsingHeader::new("DICOMWeb echo details")
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        ui.label(&self.dicomweb_echo_details);
                                    });
                            }
                        }
                    }
                    2 => {
                        ui.label(egui::RichText::new("DIMSE SCU").strong());
                        ui.separator();
                        if show_dimse_client(ui, &mut self.draft.dimse_client) {
                            self.run_dimse_echo();
                        }
                        if !self.dimse_echo_status.is_empty() {
                            let color = if self.dimse_echo_status.contains("failed") {
                                egui::Color32::RED
                            } else {
                                egui::Color32::GREEN
                            };
                            ui.colored_label(color, &self.dimse_echo_status);
                            if !self.dimse_echo_details.is_empty() {
                                egui::CollapsingHeader::new("DIMSE echo details")
                                    .default_open(false)
                                    .show(ui, |ui| {
                                        ui.label(&self.dimse_echo_details);
                                    });
                            }
                        }
                    }
                    _ => {}
                }

                // FHIR — only when archive backend
                if self.draft.backend.mode == 0 {
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new("FHIR R4").strong());
                    ui.separator();
                    ui.checkbox(&mut self.draft.fhir.enabled, "Enable FHIR R4 integration");
                    if self.draft.fhir.enabled {
                        ui.horizontal(|ui| {
                            ui.label("Mode");
                            for (i, &label) in FHIR_MODES.iter().enumerate() {
                                ui.selectable_value(&mut self.draft.fhir.mode, i, label);
                            }
                        });
                        ui.add_space(4.0);
                        match self.draft.fhir.mode {
                            0 => {
                                // local
                                egui::Grid::new("fhir_local_grid")
                                    .num_columns(2)
                                    .spacing([12.0, 4.0])
                                    .show(ui, |ui| {
                                        ui.label("Path");
                                        ui.text_edit_singleline(&mut self.draft.fhir.path);
                                        ui.end_row();
                                        ui.label("DICOMweb endpoint URL");
                                        ui.horizontal(|ui| {
                                            let scheme = if self.draft.frontend.tls_dicomweb_enabled { "https://" } else { "http://" };
                                            let port = self.draft.frontend.bind_addr.trim()
                                                .rsplit(':').next().unwrap_or("8080");
                                            let dw_path = if self.draft.frontend.path.trim().is_empty() { "/dicomweb" } else { self.draft.frontend.path.trim() };
                                            ui.label(egui::RichText::new(scheme).code());
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.dicomweb_host)
                                                .hint_text("hostname"));
                                            ui.label(egui::RichText::new(format!(":{port}{dw_path}")).code());
                                        });
                                        ui.end_row();
                                    });
                            }
                            _ => {
                                // remote
                                let mut run_fhir_echo = false;
                                let mut run_fhir_oauth_echo = false;
                                egui::Grid::new("fhir_remote_grid")
                                    .num_columns(2)
                                    .spacing([12.0, 4.0])
                                    .show(ui, |ui| {
                                        ui.label("FHIR endpoint");
                                        ui.horizontal(|ui| {
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.endpoint)
                                                .hint_text("https://fhir.example.com/fhir"));
                                            if ui.button("Test connection").clicked() {
                                                run_fhir_echo = true;
                                            }
                                        });
                                        ui.end_row();
                                        ui.label("TLS CA cert");
                                        ui.horizontal(|ui| {
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.tls_ca_cert)
                                                .hint_text("(optional, auto-filled on trust)"));
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    self.draft.fhir.tls_ca_cert = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client cert");
                                        ui.horizontal(|ui| {
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.tls_client_cert)
                                                .hint_text("(optional, for mTLS)"));
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    self.draft.fhir.tls_client_cert = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                        ui.label("TLS client key");
                                        ui.horizontal(|ui| {
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.tls_client_key)
                                                .hint_text("(optional, for mTLS)"));
                                            if ui.small_button("…").clicked()
                                                && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                    self.draft.fhir.tls_client_key = p.display().to_string();
                                                }
                                        });
                                        ui.end_row();
                                    });
                                if !self.fhir_echo_status.is_empty() {
                                    let color = if self.fhir_echo_status.starts_with("Failed") {
                                        egui::Color32::RED
                                    } else {
                                        egui::Color32::GREEN
                                    };
                                    ui.colored_label(color, &self.fhir_echo_status);
                                }
                                ui.checkbox(&mut self.draft.fhir.oauth_enabled, "OAuth 2.0 (client credentials)");
                                if self.draft.fhir.oauth_enabled {
                                    egui::Grid::new("fhir_remote_oauth_grid")
                                        .num_columns(2)
                                        .spacing([12.0, 4.0])
                                        .show(ui, |ui| {
                                            ui.label("Token endpoint");
                                            ui.horizontal(|ui| {
                                                ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.token_endpoint)
                                                    .hint_text("https://auth.example.com/oauth/token"));
                                                if ui.button("Test connection").clicked() {
                                                    run_fhir_oauth_echo = true;
                                                }
                                            });
                                            ui.end_row();
                                            ui.label("TLS CA cert");
                                            ui.horizontal(|ui| {
                                                ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.oauth_tls_ca_cert)
                                                    .hint_text("(optional, if OAuth server uses different CA)"));
                                                if ui.small_button("…").clicked()
                                                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                                                        self.draft.fhir.oauth_tls_ca_cert = p.display().to_string();
                                                    }
                                            });
                                            ui.end_row();
                                            ui.label("Client ID");
                                            ui.text_edit_singleline(&mut self.draft.fhir.client_id);
                                            ui.end_row();
                                            ui.label("Client secret");
                                            ui.add(egui::TextEdit::singleline(&mut self.draft.fhir.client_secret)
                                                .password(true));
                                            ui.end_row();
                                        });
                                    if !self.fhir_oauth_echo_status.is_empty() {
                                        let color = if self.fhir_oauth_echo_status.starts_with("Failed") {
                                            egui::Color32::RED
                                        } else {
                                            egui::Color32::GREEN
                                        };
                                        ui.colored_label(color, &self.fhir_oauth_echo_status);
                                    }
                                }
                                if run_fhir_echo { self.run_fhir_echo(); }
                                if run_fhir_oauth_echo { self.run_fhir_oauth_echo(); }
                            }
                        }
                    }
                }

                // Archive backend only (mode 0): in gateway mode the frontend relays
                // credentials to the backend instead of checking them, so there is no
                // client list to configure. Any existing [auth] block stays untouched.
                if self.draft.backend.mode == 0 {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.heading("Authentication");
                    ui.separator();
                    if let Some((idx, token)) = show_auth_panel(ui, &mut self.draft.auth) {
                        let hash = dicom_gateway::auth::hash_token(&token);
                        let ae = self.draft.auth.clients[idx].ae_title.clone();
                        self.draft.auth.clients[idx].token_hash = hash;
                        self.token_dialog = Some(TokenDialogState { ae_title: ae, token });
                    }
                }

            });
        });

        self.show_cert_dialog(&ctx);
        self.show_backend_cert_prompt_dialog(&ctx);
        self.show_token_dialog(&ctx);
    }
}
