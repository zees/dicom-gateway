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
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod models;
mod utils;
mod cert_retrieve;
mod echo;
mod components;
mod app;
mod dialogs;
mod render;

fn main() {
    use std::path::PathBuf;
    use eframe::egui;
    use models::ConfigApp;

    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("dicom-broker config")
            .with_inner_size([1000.0, 700.0]),
        ..Default::default()
    };

    eframe::run_native(
        "dicom-broker config",
        options,
        Box::new(move |_cc| Ok(Box::new(ConfigApp::load(path)))),
    )
    .expect("Failed to start GUI");
}
