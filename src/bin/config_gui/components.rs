/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
use super::models::{ArchiveEdit, AllowedCallerEdit, DicomWebBackendEdit, DimseClientEdit, RETRIEVE_METHODS};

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
        ui.text_edit_singleline(&mut dc.max_connections);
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
        ui.label("");
        if ui.button("Echo").clicked() {
            echo_clicked = true;
        }
        ui.end_row();
    });
    echo_clicked
}
