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
//! Locating, tailing and opening an instance's log files.

use std::path::{Path, PathBuf};

use dicom_gateway::{config, instance};

/// Bytes of the tail to load into the built-in viewer.
const TAIL_BYTES: u64 = 256 * 1024;

/// Configured log directory for an instance, honouring `[log] dir`.
pub fn dir_for(config_path: &Path) -> PathBuf {
    let configured = config::load(config_path).ok().and_then(|c| c.log.dir);
    instance::log_dir(config_path, configured.as_deref())
}

/// Newest log file, or an explanation of why there is none.
///
/// Distinguishing "logging is switched off" from "the service has never run"
/// matters: the two need completely different fixes.
pub fn newest(config_path: &Path) -> Result<PathBuf, String> {
    let cfg = config::load(config_path);
    let configured = cfg.as_ref().ok().and_then(|c| c.log.dir.clone());

    if let Ok(cfg) = &cfg
        && !cfg.log.file
    {
        return Err(format!(
            "This instance does not write log files — set `file = true` under [log] in {}.",
            config_path.display()
        ));
    }

    instance::latest_log_file(config_path, configured.as_deref()).ok_or_else(|| {
        format!(
            "No log file yet in {} — the service has not started since logging was enabled.",
            dir_for(config_path).display()
        )
    })
}

/// Hand a path to the desktop's default handler.
pub fn open_external(path: &Path) -> Result<(), String> {
    opener::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))
}

/// Read the tail of a log file for the built-in viewer.
///
/// Reading the tail rather than the whole file keeps a long-running instance's
/// multi-megabyte log from stalling the UI, and reading from a byte offset can
/// split a UTF-8 sequence — so the first partial line is dropped.
pub fn tail(path: &Path) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};

    let mut file =
        std::fs::File::open(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let len = file
        .metadata()
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
        .len();

    let truncated = len > TAIL_BYTES;
    if truncated {
        file.seek(SeekFrom::Start(len - TAIL_BYTES))
            .map_err(|e| format!("cannot seek {}: {e}", path.display()))?;
    }

    let mut buf = Vec::new();
    file.read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;

    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated && let Some(nl) = text.find('\n') {
        text = text[nl + 1..].to_string();
    }
    Ok(text)
}

/// Delete an instance's log files older than `days`.
///
/// A running gateway prunes on its own, on startup and after every rotation.
/// This stays because the tray also manages instances that are stopped, or
/// that were configured with `retain_days = 0`, and because an operator who
/// has just freed disk space wants the effect now rather than at the next
/// rotation.  Returns how many files were removed.
pub fn prune(config_path: &Path, days: u64) -> Result<usize, String> {
    Ok(instance::prune_logs(
        &dir_for(config_path),
        &config::instance_name(config_path),
        days,
        0,
        None,
    ))
}
