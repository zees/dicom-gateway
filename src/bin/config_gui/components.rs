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
use super::models::{ArchiveEdit, AllowedCallerEdit, AuthEdit, ClientAuthEdit, DicomWebBackendEdit, DimseClientEdit, AUTH_MODES, RETRIEVE_METHODS};

pub(super) fn show_archive(ui: &mut egui::Ui, arc: &mut ArchiveEdit) {
    egui::Grid::new("arc_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Directory");
        ui.horizontal(|ui| {
            ui.text_edit_singleline(&mut arc.dir);
            if ui.small_button("…").clicked()
                && let Some(p) = rfd::FileDialog::new().pick_folder() {
                    arc.dir = p.display().to_string();
                }
        });
        ui.end_row();
        ui.label("Allow delete (DICOMWeb)");
        ui.checkbox(&mut arc.allow_delete, "");
        ui.end_row();
        ui.label("Change feed (/changes)");
        ui.checkbox(&mut arc.changes, "");
        ui.end_row();
        if arc.changes {
            ui.label("Change entries kept");
            ui.add(egui::TextEdit::singleline(&mut arc.changes_retain).desired_width(80.0))
                .on_hover_text("0 keeps every entry. A client offline longer than this window \
                                is told to do a full refresh.");
            ui.end_row();
        }
        ui.label("Archive browser");
        ui.checkbox(&mut arc.browser, "")
            .on_hover_text("A read-only page searching the archive over QIDO-RS. \
                            No login: anyone who can reach its address sees every study.");
        ui.end_row();
        if arc.browser {
            ui.label("Browser address");
            ui.add(egui::TextEdit::singleline(&mut arc.browser_bind_addr).desired_width(160.0));
            ui.end_row();
        }
    });
}

pub(super) fn show_allowed_callers(ui: &mut egui::Ui, arc: &mut ArchiveEdit) {
    egui::Grid::new("ac_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Accept any AET");
        ui.checkbox(&mut arc.accept_any_aet, "");
        ui.end_row();
    });
    ui.add_space(4.0);
    ui.label("Allowed callers:");
    let mut to_remove: Option<usize> = None;
    for (i, caller) in arc.allowed_callers.iter_mut().enumerate() {
        ui.push_id(i + 10000, |ui| {
            ui.horizontal(|ui| {
                ui.label("IP:");
                ui.add(egui::TextEdit::singleline(&mut caller.ip).desired_width(120.0));
                ui.label("AET:");
                ui.add(egui::TextEdit::singleline(&mut caller.aet).desired_width(120.0));
                if ui.small_button("X").clicked() {
                    to_remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = to_remove {
        arc.allowed_callers.remove(i);
    }
    if ui.small_button("+ Add caller").clicked() {
        arc.allowed_callers.push(AllowedCallerEdit::default());
    }
}

pub(super) fn show_dw_backend(ui: &mut egui::Ui, dw: &mut DicomWebBackendEdit) -> bool {
    let mut echo_clicked = false;
    egui::Grid::new("dw_be_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Endpoint + path");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dw.endpoint)
                    .desired_width(240.0)
                    .hint_text("https://127.0.0.1:5136"),
            );
            ui.label("Path");
            ui.add(
                egui::TextEdit::singleline(&mut dw.path)
                    .desired_width(180.0)
                    .hint_text("/dicomweb"),
            );
        });
        ui.end_row();
        ui.label("Use TLS");
        ui.checkbox(&mut dw.use_tls, "HTTPS + certificate validation");
        ui.end_row();
        if dw.use_tls {
            ui.label("TLS server name");
            ui.text_edit_singleline(&mut dw.tls_server_name);
            ui.end_row();
            ui.label("TLS CA cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_ca_cert);
                if ui.small_button("...").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_ca_cert = p.display().to_string();
                    }
            });
            ui.end_row();
            ui.label("TLS client cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_client_cert);
                if ui.small_button("...").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_client_cert = p.display().to_string();
                    }
            });
            ui.end_row();
            ui.label("TLS client key");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dw.tls_client_key);
                if ui.small_button("...").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dw.tls_client_key = p.display().to_string();
                    }
            });
            ui.end_row();
        }
        ui.label("Backend token");
        ui.add(
            egui::TextEdit::singleline(&mut dw.auth_token)
                .password(true)
                .hint_text("(none)"),
        )
        .on_hover_text(
            "Token presented to the backend for clients that cannot authenticate \
             themselves (e.g. a DIMSE SCU with no User Identity support). A token \
             presented by the client is relayed instead of this one.",
        );
        ui.end_row();
        ui.label("Parallel retrieve threshold");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dw.parallel_retrieve_threshold)
                    .desired_width(70.0)
                    .hint_text("disabled"),
            );
            ui.label("instances   Max connections");
            ui.add(
                egui::TextEdit::singleline(&mut dw.max_parallel_connections)
                    .desired_width(50.0)
                    .hint_text("20"),
            );
            ui.label("Acquire timeout");
            ui.add(
                egui::TextEdit::singleline(&mut dw.acquire_timeout_secs)
                    .desired_width(50.0)
                    .hint_text("300"),
            )
            .on_hover_text(
                "Seconds a retrieve waits for a free connection before failing.                  The pool is shared between concurrent retrieves, so no single                  one can monopolise it. 0 = wait forever.",
            );
            ui.label("s");
        });
        ui.end_row();
        ui.label("");
        if ui.button("Echo").clicked() {
            echo_clicked = true;
        }
        ui.end_row();
    });
    echo_clicked
}

/// Renders the Authentication panel.
/// Returns `Some((client_index, generated_token))` when "Generate token" is clicked.
pub(super) fn show_auth_panel(ui: &mut egui::Ui, auth: &mut AuthEdit) -> Option<(usize, String)> {
    let mut result: Option<(usize, String)> = None;

    ui.checkbox(&mut auth.enabled, "Enable JWT authentication");
    if !auth.enabled {
        return None;
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Mode");
        ui.selectable_value(&mut auth.mode, 0, AUTH_MODES[0]);
        let remote_resp = ui.add_enabled(false, egui::Button::selectable(auth.mode == 1, AUTH_MODES[1]));
        remote_resp.on_disabled_hover_text("Not yet implemented (future: external JWKS endpoint)");
    });
    ui.add_space(4.0);

    egui::Grid::new("auth_key_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Secret key (hex)");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut auth.secret_key)
                    .desired_width(400.0)
                    .hint_text("(auto-generated on save if empty)"),
            );
            if ui.small_button("Regenerate").clicked() {
                auth.secret_key = dicom_gateway::auth::generate_secret_key();
            }
        });
        ui.end_row();
    });

    ui.add_space(4.0);
    ui.label(egui::RichText::new("Clients").strong());

    let mut to_remove: Option<usize> = None;
    for (i, client) in auth.clients.iter_mut().enumerate() {
        ui.push_id(i + 90000, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut client.ae_title)
                        .desired_width(100.0)
                        .hint_text("AE Title"),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut client.description)
                        .desired_width(160.0)
                        .hint_text("Description"),
                );
                let hash_display = if client.token_hash.is_empty() {
                    "(no token)".to_string()
                } else {
                    format!("sha256:{}", &client.token_hash[..8.min(client.token_hash.len())])
                };
                ui.monospace(hash_display);
                if ui.small_button("Generate token").clicked()
                    && let Ok(token) = dicom_gateway::auth::generate_token(&auth.secret_key, &client.ae_title) {
                        result = Some((i, token));
                    }
                if ui.small_button("X").clicked() {
                    to_remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = to_remove {
        auth.clients.remove(i);
    }
    if ui.small_button("+ Add client").clicked() {
        auth.clients.push(ClientAuthEdit::default());
    }

    result
}

pub(super) fn show_dimse_client(ui: &mut egui::Ui, dc: &mut DimseClientEdit) -> bool {
    let mut echo_clicked = false;
    egui::Grid::new("dc_grid").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        ui.label("Host");
        ui.text_edit_singleline(&mut dc.host);
        ui.end_row();
        ui.label("Port");
        ui.text_edit_singleline(&mut dc.port);
        ui.end_row();
        ui.label("Calling AE Title");
        ui.text_edit_singleline(&mut dc.calling_aet);
        ui.end_row();
        ui.label("Called AE Title");
        ui.text_edit_singleline(&mut dc.called_aet);
        ui.end_row();
        ui.label("Max connections");
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut dc.max_connections).desired_width(50.0));
            ui.label("Acquire timeout");
            ui.add(
                egui::TextEdit::singleline(&mut dc.acquire_timeout_secs)
                    .desired_width(50.0)
                    .hint_text("300"),
            )
            .on_hover_text(
                "Seconds an operation waits for a free outbound association before                  failing. A connection is held for a whole C-GET/C-MOVE transfer,                  so without this a queued caller can wait minutes. 0 = wait forever.",
            );
            ui.label("s");
        });
        ui.end_row();
        ui.label("Max PDU length");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dc.max_pdu).desired_width(70.0).hint_text("262144"),
            )
            .on_hover_text(
                "Largest PDU the gateway accepts on an association it opens. On a \
                 C-GET this bounds the C-STORE PDUs the PACS sends back, so a small \
                 value costs a round trip per fragment of every instance.",
            );
            ui.label("bytes");
        });
        ui.end_row();
        ui.label("Parallel retrieve");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut dc.parallel_retrieve_threshold)
                    .desired_width(50.0)
                    .hint_text("50"),
            )
            .on_hover_text(
                "Instances in a retrieve scope from which it is split over several \
                 C-GET associations. One association costs a round trip per instance, \
                 so a large study gains most. 0 keeps one association, for a PACS that \
                 tolerates only one.",
            );
            ui.label("instances over");
            ui.add(
                egui::TextEdit::singleline(&mut dc.retrieve_associations)
                    .desired_width(40.0)
                    .hint_text("4"),
            )
            .on_hover_text("C-GET associations one split retrieve may use at once.");
            ui.label("associations");
        });
        ui.end_row();
        ui.label("Retrieve method");
        egui::ComboBox::from_id_salt("retrieve_method")
            .selected_text(RETRIEVE_METHODS[dc.retrieve_method])
            .show_ui(ui, |ui| {
                for (i, &m) in RETRIEVE_METHODS.iter().enumerate() {
                    ui.selectable_value(&mut dc.retrieve_method, i, m);
                }
            });
        ui.end_row();
        if dc.retrieve_method == 1 {
            ui.label("Move AET");
            ui.text_edit_singleline(&mut dc.move_aet);
            ui.end_row();
            ui.label("Move port");
            ui.text_edit_singleline(&mut dc.move_port);
            ui.end_row();
        }
        ui.label("Extra SOP classes");
        ui.add(
            egui::TextEdit::multiline(&mut dc.extra_sop_classes)
                .desired_rows(2)
                .hint_text("one UID per line"),
        )
        .on_hover_text(
            "Private (vendor) storage SOP Class UIDs to propose to the PACS on top of \
             the built-in set.",
        );
        ui.end_row();
        ui.label("Use TLS");
        ui.checkbox(&mut dc.use_tls, "DICOM-TLS");
        ui.end_row();
        if dc.use_tls {
            ui.label("TLS server name");
            ui.text_edit_singleline(&mut dc.tls_server_name);
            ui.end_row();
            ui.label("TLS CA cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dc.tls_ca_cert);
                if ui.small_button("…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dc.tls_ca_cert = p.display().to_string();
                    }
            });
            ui.end_row();
            ui.label("TLS client cert");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dc.tls_client_cert);
                if ui.small_button("…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dc.tls_client_cert = p.display().to_string();
                    }
            });
            ui.end_row();
            ui.label("TLS client key");
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut dc.tls_client_key);
                if ui.small_button("…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_file() {
                        dc.tls_client_key = p.display().to_string();
                    }
            });
            ui.end_row();
        }
        ui.label("Backend token");
        ui.add(
            egui::TextEdit::singleline(&mut dc.auth_token)
                .password(true)
                .hint_text("(none)"),
        )
        .on_hover_text(
            "JWT presented to the PACS as a User Identity sub-item for clients that \
             cannot authenticate themselves. A token presented by the client is \
             relayed instead of this one.",
        );
        ui.end_row();
        ui.label("");
        if ui.button("Echo").clicked() {
            echo_clicked = true;
        }
        ui.end_row();
    });
    echo_clicked
}
