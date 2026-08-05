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
//! Size-rolling log file with age- and count-based retention.
//!
//! `tracing-appender` cannot do this on its own: `RollingFileAppender` rotates
//! on wall-clock periods only, never on size.  What it does give us is
//! `non_blocking`, which drives any `io::Write` from a single dedicated thread
//! — so this writer needs no locking and no atomics.
//!
//! Rolled files are named exactly like the file a fresh process start opens,
//! `<YYYYMMDD>_<HHMMSS>_<stem>.log`.  That is what keeps `instance::log_files`,
//! `instance::latest_log_file` and the tray's log viewer working unchanged: the
//! timestamp prefix sorts lexicographically, so the newest file is still the
//! string maximum, and no file ever has to be renamed on rotation.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;

use crate::instance;

pub struct RotatingLogFile {
    dir: PathBuf,
    /// Instance name — the config file stem, e.g. `archive`.
    stem: String,
    /// Roll once the open file would grow past this. 0 disables rolling.
    max_size: u64,
    retain_days: u64,
    max_files: usize,
    file: File,
    /// Path of the open file — kept so pruning can exempt it.
    path: PathBuf,
    /// Bytes in the currently open file, including anything it already held.
    written: u64,
    /// Stamp of the open file — the floor the next name must clear.
    stamp: NaiveDateTime,
    /// Rotation failure already reported; see `roll`.
    warned: bool,
}

impl RotatingLogFile {
    /// Open the first file of a run and sweep the directory once.
    pub fn new(
        dir: &Path,
        stem: &str,
        max_size: u64,
        retain_days: u64,
        max_files: usize,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;

        // Seed the floor from what the previous run left behind: a run that
        // rolled fast enough to mint stamps ahead of the clock must not be
        // followed by names that sort below them.
        let floor = instance::log_files(dir, stem)
            .first()
            .and_then(|p| stamp_of(p));
        let (path, stamp) = mint_path(dir, stem, floor);
        let file = open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);

        let this = Self {
            dir: dir.to_path_buf(),
            stem: stem.to_string(),
            max_size,
            retain_days,
            max_files,
            file,
            written,
            stamp,
            warned: false,
            path,
        };
        instance::prune_logs(dir, stem, retain_days, max_files, Some(&this.path));
        Ok(this)
    }

    /// Switch to a freshly named file, then prune.
    ///
    /// A failure here must not cost us the log: on any error we keep writing to
    /// the file we already have, which grows past `max_size` but stays
    /// readable.  There is no way to log a logging failure, hence stderr — once
    /// per writer, because the condition that broke rotation (a full disk, a
    /// directory gone read-only) will still hold on the next attempt.
    fn roll(&mut self) {
        let (path, stamp) = mint_path(&self.dir, &self.stem, Some(self.stamp));
        match open(&path) {
            Ok(file) => {
                self.file = file;
                self.written = 0;
                self.stamp = stamp;
                self.warned = false;
                self.path = path;
                instance::prune_logs(
                    &self.dir,
                    &self.stem,
                    self.retain_days,
                    self.max_files,
                    Some(&self.path),
                );
            }
            Err(e) if !self.warned => {
                self.warned = true;
                eprintln!(
                    "dicom-gateway: cannot roll log file to {}: {e} — continuing in the current file",
                    path.display()
                );
            }
            Err(_) => {}
        }
    }
}

impl Write for RotatingLogFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Rolling *before* the write is what keeps every file at or below the
        // limit.  `written > 0` is the escape hatch for an event larger than
        // `max_size`: it lands whole in a file of its own rather than rolling
        // forever on a buffer that can never fit.
        //
        // No line is ever split across two files: `fmt::Layer` formats a whole
        // event into a thread-local buffer and hands it over in one `write`,
        // and `NonBlocking` forwards each such call as a single message.
        if self.max_size > 0 && self.written > 0 && self.written + buf.len() as u64 > self.max_size {
            self.roll();
        }

        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

const STAMP: &str = "%Y%m%d_%H%M%S";

/// The stamp a log file name starts with, if it has one.
fn stamp_of(path: &Path) -> Option<NaiveDateTime> {
    let name = path.file_name()?.to_str()?;
    NaiveDateTime::parse_from_str(name.get(..15)?, STAMP).ok()
}

/// A free `<YYYYMMDD>_<HHMMSS>_<stem>.log` path in `dir`, strictly after
/// `floor`, together with the stamp it used.
///
/// Two rolls inside one second — over `max_size` bytes logged in under a
/// second, which a debug-level burst reaches — would collide, so the stamp
/// walks forward a second at a time until the name is free.  Bumping the
/// timestamp rather than appending a `-1`-style suffix is deliberate: any
/// suffix inserted before `_<stem>.log` sorts *below* the unsuffixed name
/// (`-` and `.` are both under `_` in ASCII), which would leave the newest
/// file no longer the string maximum and quietly break `latest_log_file`.
///
/// `floor` is what makes that bumping safe in the presence of pruning.  Once
/// the clock has been outrun, a deletion frees an *earlier* name, and minting
/// from the bare clock would hand that name to the newest file — leaving the
/// file being written sorting below files that were already closed.
fn mint_path(dir: &Path, stem: &str, floor: Option<NaiveDateTime>) -> (PathBuf, NaiveDateTime) {
    let now = chrono::Local::now().naive_local();
    let mut at = match floor {
        Some(floor) => now.max(floor + chrono::Duration::seconds(1)),
        None => now,
    };
    loop {
        let path = dir.join(format!("{}_{stem}.log", at.format(STAMP)));
        if !path.exists() {
            return (path, at);
        }
        at += chrono::Duration::seconds(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_line(f: &mut RotatingLogFile, bytes: usize) {
        let mut line = vec![b'x'; bytes - 1];
        line.push(b'\n');
        f.write_all(&line).unwrap();
    }

    #[test]
    fn rolls_once_the_file_would_pass_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingLogFile::new(dir.path(), "gw", 1000, 0, 0).unwrap();

        for _ in 0..5 {
            write_line(&mut f, 300);
        }
        drop(f);

        let files = instance::log_files(dir.path(), "gw");
        assert_eq!(files.len(), 2, "1500 bytes at a 1000-byte limit is two files");
        for path in &files {
            let len = path.metadata().unwrap().len();
            assert!(len <= 1000, "{} is {len} bytes", path.display());
        }
    }

    #[test]
    fn an_event_larger_than_the_limit_lands_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingLogFile::new(dir.path(), "gw", 100, 0, 0).unwrap();

        write_line(&mut f, 10);
        write_line(&mut f, 500);
        drop(f);

        let files = instance::log_files(dir.path(), "gw");
        assert_eq!(files.len(), 2);
        // Newest first: the oversized event is alone in its own file, not split.
        assert_eq!(files[0].metadata().unwrap().len(), 500);
    }

    #[test]
    fn max_size_zero_never_rolls() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingLogFile::new(dir.path(), "gw", 0, 0, 0).unwrap();

        for _ in 0..20 {
            write_line(&mut f, 500);
        }
        drop(f);

        assert_eq!(instance::log_files(dir.path(), "gw").len(), 1);
    }

    /// Two rolls in the same second must yield distinct names *and* leave the
    /// newest file the lexicographic maximum, which is what `latest_log_file`
    /// and the tray's "newest first" ordering both rely on.
    #[test]
    fn same_second_rolls_stay_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingLogFile::new(dir.path(), "gw", 100, 0, 0).unwrap();

        for _ in 0..4 {
            write_line(&mut f, 90);
        }
        drop(f);

        let files = instance::log_files(dir.path(), "gw");
        assert_eq!(files.len(), 4);

        let mut names: Vec<_> = files.iter().map(|p| p.file_name().unwrap()).collect();
        names.dedup();
        assert_eq!(names.len(), 4, "names collided");

        // `log_files` sorts newest-first by name; the newest file is the one
        // still holding the last write.
        assert_eq!(files[0].metadata().unwrap().len(), 90);
    }

    /// Rolling and pruning interact: a deletion frees an earlier name, and a
    /// writer minting from the bare clock would reuse it for the file it is
    /// writing — which then no longer sorts newest.  The count *and* the
    /// ordering have to survive.
    #[test]
    fn rolling_prunes_surplus_files_without_losing_the_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = RotatingLogFile::new(dir.path(), "gw", 100, 0, 3).unwrap();

        for _ in 0..10 {
            write_line(&mut f, 90);
        }
        write_line(&mut f, 20);
        let open = f.path.clone();
        drop(f);

        let files = instance::log_files(dir.path(), "gw");
        assert_eq!(files.len(), 3);
        // `log_files` sorts newest-first by name, and the file still being
        // written must be at the front of it.
        assert_eq!(files[0], open);
        assert_eq!(
            instance::latest_log_file(&dir.path().join("gw.toml"), Some(dir.path())),
            Some(open)
        );
    }

    #[test]
    fn other_instances_in_a_shared_folder_are_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("20200101_000000_other.log");
        std::fs::write(&other, b"keep me").unwrap();

        let mut f = RotatingLogFile::new(dir.path(), "gw", 100, 0, 1).unwrap();
        for _ in 0..5 {
            write_line(&mut f, 90);
        }
        drop(f);

        assert!(other.exists(), "pruning crossed instance boundaries");
        assert_eq!(instance::log_files(dir.path(), "gw").len(), 1);
    }
}
