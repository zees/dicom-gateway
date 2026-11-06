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
//! The disk spool between the audit writer and the syslog sender (plan 43
//! step 4, design decision 4).
//!
//! Messages are appended to segment files of at most [`SEGMENT_BYTES`], each
//! record a 4-byte big-endian length and the message. The sender reads from
//! the committed position and moves it on once the ARR has a batch; the
//! position lives in `committed`, replaced by rename. Segments wholly before
//! it are deleted. A restart resumes from `committed`, so a message is sent
//! at least once; one that was on the wire when the connection broke may be
//! sent twice.
//!
//! Over `max_bytes` of unsent messages the *newest* is dropped and counted:
//! the oldest records are the ones an investigation needs.

use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};

/// Largest segment file; a single larger message gets a segment of its own.
const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
const HEADER: u64 = 4;
const COMMITTED: &str = "committed";

/// A place in the spool: segment number and byte offset in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Position {
    pub segment: u64,
    pub offset: u64,
}

/// A spooled message and the position just after it.
#[derive(Debug)]
pub struct Spooled {
    pub message: Vec<u8>,
    pub next: Position,
}

pub struct Spool {
    dir: PathBuf,
    max_bytes: u64,
    state: Mutex<State>,
    /// Messages dropped because the spool was full, not yet reported.
    dropped: AtomicU64,
}

struct State {
    file: File,
    /// The segment being appended to, and its length.
    end: Position,
    committed: Position,
    /// Bytes from `committed` to `end`, headers included.
    pending: u64,
}

fn segment_path(dir: &Path, segment: u64) -> PathBuf {
    dir.join(format!("{segment:020}.seg"))
}

fn segments(dir: &Path) -> Result<Vec<u64>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("Cannot read {}", dir.display()))? {
        let name = entry?.file_name();
        if let Some(n) = name.to_str().and_then(|n| n.strip_suffix(".seg")).and_then(|n| n.parse().ok()) {
            found.push(n);
        }
    }
    found.sort_unstable();
    Ok(found)
}

/// The length of the complete records at the start of `path`: a message cut
/// off by a crash mid-append is not one.
fn complete_length(path: &Path) -> Result<u64> {
    let file = File::open(path).with_context(|| format!("Cannot read the audit spool segment {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let total = reader.get_ref().metadata()?.len();
    let mut at = 0;
    loop {
        let mut len = [0u8; HEADER as usize];
        if at + HEADER > total || reader.read_exact(&mut len).is_err() {
            return Ok(at);
        }
        let next = at + HEADER + u32::from_be_bytes(len) as u64;
        if next > total {
            return Ok(at);
        }
        reader.seek_relative(next as i64 - (at + HEADER) as i64)?;
        at = next;
    }
}

impl Spool {
    /// Open the spool in `dir`, creating it when needed, and pick up where the
    /// last run left off.
    pub fn open(dir: &Path, max_bytes: u64) -> Result<Self> {
        fs::create_dir_all(dir).with_context(|| format!("Cannot create the audit spool {}", dir.display()))?;
        // Patient IDs and names, queries, who did what: readable by the
        // service account only, as the repository is.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("Cannot restrict {}", dir.display()))?;
        }
        let mut committed = read_committed(dir)?;
        let mut existing = segments(dir)?;
        for &old in existing.iter().filter(|&&s| s < committed.segment) {
            let _ = fs::remove_file(segment_path(dir, old));
        }
        existing.retain(|&s| s >= committed.segment);
        if existing.first().is_some_and(|&first| first > committed.segment) {
            committed = Position { segment: existing[0], offset: 0 };
        }
        let last = existing.last().copied().unwrap_or(committed.segment);
        let last_path = segment_path(dir, last);
        let length = if last_path.exists() { complete_length(&last_path)? } else { 0 };
        let context = || format!("Cannot open the audit spool segment {}", last_path.display());
        // A handle opened for appending may not truncate (Windows).
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&last_path)
            .and_then(|f| f.set_len(length))
            .with_context(context)?;
        let file = OpenOptions::new().append(true).open(&last_path).with_context(context)?;

        let mut pending = 0;
        for &s in &existing {
            pending += if s == last { length } else { fs::metadata(segment_path(dir, s))?.len() };
        }
        committed.offset = committed.offset.min(if committed.segment == last { length } else { u64::MAX });
        pending = pending.saturating_sub(committed.offset);
        Ok(Spool {
            dir: dir.to_path_buf(),
            max_bytes,
            state: Mutex::new(State { file, end: Position { segment: last, offset: length }, committed, pending }),
            dropped: AtomicU64::new(0),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Append `messages`, synced to disk before this returns. Messages that
    /// do not fit are dropped and counted ([`Self::take_dropped`]).
    pub fn append(&self, messages: &[Vec<u8>]) -> Result<()> {
        let mut state = self.state();
        let mut lost = 0;
        for message in messages {
            let record = HEADER + message.len() as u64;
            if state.pending + record > self.max_bytes {
                lost += 1;
                continue;
            }
            if state.end.offset > 0 && state.end.offset + record > SEGMENT_BYTES {
                state.file.sync_data()?;
                let segment = state.end.segment + 1;
                state.file = OpenOptions::new().create(true).append(true).open(segment_path(&self.dir, segment))?;
                state.end = Position { segment, offset: 0 };
            }
            let mut buf = Vec::with_capacity(record as usize);
            buf.extend_from_slice(&(message.len() as u32).to_be_bytes());
            buf.extend_from_slice(message);
            state.file.write_all(&buf)?;
            state.end.offset += record;
            state.pending += record;
        }
        state.file.sync_data()?;
        if lost > 0 {
            self.dropped.fetch_add(lost, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Up to `max` messages from the committed position on.
    pub fn read(&self, max: usize) -> Result<Vec<Spooled>> {
        let (mut at, end) = {
            let state = self.state();
            (state.committed, state.end)
        };
        let mut out = Vec::new();
        let mut reader: Option<BufReader<File>> = None;
        while out.len() < max && at < end {
            let limit = if at.segment == end.segment {
                end.offset
            } else {
                fs::metadata(segment_path(&self.dir, at.segment)).map(|m| m.len()).unwrap_or(0)
            };
            if at.offset >= limit {
                at = Position { segment: at.segment + 1, offset: 0 };
                reader = None;
                continue;
            }
            let r = match reader.as_mut() {
                Some(r) => r,
                None => {
                    let mut file = File::open(segment_path(&self.dir, at.segment))?;
                    file.seek(SeekFrom::Start(at.offset))?;
                    reader.insert(BufReader::new(file))
                }
            };
            let mut len = [0u8; HEADER as usize];
            r.read_exact(&mut len)?;
            let mut message = vec![0; u32::from_be_bytes(len) as usize];
            r.read_exact(&mut message)?;
            at.offset += HEADER + message.len() as u64;
            out.push(Spooled { message, next: at });
        }
        Ok(out)
    }

    /// The ARR has everything before `to`: move the committed position there
    /// and delete the segments wholly before it.
    pub fn commit(&self, to: Position) -> Result<()> {
        let mut state = self.state();
        if to <= state.committed {
            return Ok(());
        }
        let tmp = self.dir.join("committed.tmp");
        fs::write(&tmp, format!("{} {}", to.segment, to.offset))?;
        fs::rename(&tmp, self.dir.join(COMMITTED))?;
        let mut sent = 0;
        for segment in state.committed.segment..to.segment {
            let path = segment_path(&self.dir, segment);
            let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            sent += len - if segment == state.committed.segment { state.committed.offset } else { 0 };
            let _ = fs::remove_file(path);
        }
        sent += to.offset;
        sent -= if to.segment == state.committed.segment { state.committed.offset } else { 0 };
        state.pending = state.pending.saturating_sub(sent);
        state.committed = to;
        Ok(())
    }

    /// Bytes waiting to be sent.
    pub fn pending(&self) -> u64 {
        self.state().pending
    }

    /// Messages dropped for want of space since the last call.
    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }
}

fn read_committed(dir: &Path) -> Result<Position> {
    let text = match fs::read_to_string(dir.join(COMMITTED)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Position::default()),
        Err(e) => return Err(e).context("Cannot read the audit spool position"),
    };
    let mut parts = text.split_whitespace().map(str::parse::<u64>);
    match (parts.next(), parts.next()) {
        (Some(Ok(segment)), Some(Ok(offset))) => Ok(Position { segment, offset }),
        _ => anyhow::bail!("{} is damaged: {text:?}", dir.join(COMMITTED).display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn messages(spooled: &[Spooled]) -> Vec<String> {
        spooled.iter().map(|s| String::from_utf8(s.message.clone()).unwrap()).collect()
    }

    #[test]
    fn appended_messages_are_read_in_order_until_committed() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 1 << 20).unwrap();
        spool.append(&[b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]).unwrap();
        assert_eq!(spool.pending(), 3 * HEADER + 11);

        let first = spool.read(2).unwrap();
        assert_eq!(messages(&first), ["one", "two"]);
        assert_eq!(messages(&spool.read(10).unwrap()), ["one", "two", "three"], "nothing committed yet");
        spool.commit(first[1].next).unwrap();
        assert_eq!(messages(&spool.read(10).unwrap()), ["three"]);
        assert_eq!(spool.pending(), HEADER + 5);
    }

    #[test]
    fn a_restart_resumes_from_the_committed_position() {
        let dir = tempfile::tempdir().unwrap();
        {
            let spool = Spool::open(dir.path(), 1 << 20).unwrap();
            spool.append(&[b"sent".to_vec(), b"unsent".to_vec()]).unwrap();
            let read = spool.read(1).unwrap();
            spool.commit(read[0].next).unwrap();
        }
        let spool = Spool::open(dir.path(), 1 << 20).unwrap();
        assert_eq!(spool.pending(), HEADER + 6);
        spool.append(&[b"later".to_vec()]).unwrap();
        assert_eq!(messages(&spool.read(10).unwrap()), ["unsent", "later"]);
    }

    #[test]
    fn a_torn_record_is_cut_off_on_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let spool = Spool::open(dir.path(), 1 << 20).unwrap();
            spool.append(&[b"whole".to_vec()]).unwrap();
        }
        let mut file = OpenOptions::new().append(true).open(segment_path(dir.path(), 0)).unwrap();
        file.write_all(&[0, 0, 0, 9, b'h', b'a']).unwrap();
        drop(file);
        let spool = Spool::open(dir.path(), 1 << 20).unwrap();
        spool.append(&[b"next".to_vec()]).unwrap();
        assert_eq!(messages(&spool.read(10).unwrap()), ["whole", "next"]);
    }

    #[test]
    fn segments_roll_over_and_sent_ones_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 64 << 20).unwrap();
        let big = vec![b'x'; 3 << 20];
        spool.append(&[big.clone(), big.clone(), b"small".to_vec()]).unwrap();
        assert_eq!(segments(dir.path()).unwrap(), [0, 1]);

        let read = spool.read(10).unwrap();
        assert_eq!(read.len(), 3);
        assert_eq!(read[2].message, b"small");
        spool.commit(read[1].next).unwrap();
        assert_eq!(segments(dir.path()).unwrap(), [1], "segment 0 was sent");
        spool.commit(read[2].next).unwrap();
        assert_eq!(spool.pending(), 0);

        let reopened = Spool::open(dir.path(), 64 << 20).unwrap();
        assert!(reopened.read(10).unwrap().is_empty());
        assert_eq!(reopened.pending(), 0);
    }

    #[test]
    fn a_full_spool_drops_the_newest_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 2 * (HEADER + 4)).unwrap();
        spool.append(&[b"keep".to_vec(), b"also".to_vec(), b"lost".to_vec()]).unwrap();
        assert_eq!(messages(&spool.read(10).unwrap()), ["keep", "also"]);
        assert_eq!(spool.take_dropped(), 1);
        assert_eq!(spool.take_dropped(), 0);

        let read = spool.read(1).unwrap();
        spool.commit(read[0].next).unwrap();
        spool.append(&[b"fits".to_vec()]).unwrap();
        assert_eq!(messages(&spool.read(10).unwrap()), ["also", "fits"]);
    }
}
