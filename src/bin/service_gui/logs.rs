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

/// Every log file belonging to an instance, newest first.
pub fn all_for(config_path: &Path) -> Vec<PathBuf> {
    let suffix = format!("_{}.log", config::instance_name(config_path));
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir_for(config_path))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(&suffix))
        })
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files
}

/// Delete an instance's log files older than `days`.
///
/// The gateway opens a new log on every start and never prunes, so a
/// long-lived deployment folder grows without bound.  Returns how many files
/// were removed.
pub fn prune(config_path: &Path, days: u64) -> Result<usize, String> {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(days * 86_400))
        .ok_or_else(|| "retention window is out of range".to_string())?;

    let mut removed = 0;
    // Keep the newest file whatever its age: it is the one the running service
    // is writing to.
    for path in all_for(config_path).into_iter().skip(1) {
        let Ok(modified) = path.metadata().and_then(|m| m.modified()) else {
            continue;
        };
        if modified < cutoff && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}
