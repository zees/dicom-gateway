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

    let app = if let Some(arg) = std::env::args().nth(1) {
        // Explicit path given on the command line — use it directly.
        ConfigApp::load(PathBuf::from(arg))
    } else {
        // Scan the current directory for *.toml files.
        let mut toml_files: Vec<PathBuf> = std::fs::read_dir(".")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.is_file() && p.extension().is_some_and(|x| x == "toml") {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        toml_files.sort();

        match toml_files.len() {
            0 => ConfigApp::load(PathBuf::from("config.toml")),
            1 => ConfigApp::load(toml_files.remove(0)),
            _ => ConfigApp::for_selection(toml_files),
        }
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("dicom-gateway config")
            .with_inner_size([1000.0, 700.0]),
        ..Default::default()
    };

    eframe::run_native(
        "dicom-gateway config",
        options,
        Box::new(move |_cc| Ok(Box::new(app))),
    )
    .expect("Failed to start GUI");
}
