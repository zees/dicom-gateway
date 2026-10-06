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
//! The Log tab's file viewer: this instance's log files on disk, read a page
//! at a time.
//!
//! A file is as large as `[log] max_file_size` lets it grow — unbounded when
//! that is 0 — so nothing here holds a whole file in memory or ships it whole
//! to the page. A page is at most [`MAX_LIMIT`] records and costs at most
//! [`SCAN_BUDGET`] bytes of reading whatever the filter matches; it reports
//! the offsets it stopped at, and the page asks from there for the next one.
//! Whoever wants the whole file downloads it, which streams.
//!
//! A *record* is one event: the line carrying its timestamp plus any lines
//! after it that do not (a message with newlines in it, a panic's backtrace).
//! Records are what the level filter judges and what a page never splits, so
//! a continuation line is never shown without the line that explains it.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path as FsPath, PathBuf},
    time::UNIX_EPOCH,
};

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::stream;
use serde::{Deserialize, Serialize};

use dicom_gateway::instance;

use super::server::{AdminState, ApiError};

/// Records per page when the page does not say.
const DEFAULT_LIMIT: usize = 500;
/// Records per page at most, whatever the page asks for.
const MAX_LIMIT: usize = 2000;
/// Bytes one request may read before it returns what it has.
///
/// What keeps a filter that matches nothing from reading a gigabyte file in
/// one request: the page gets an empty result with an offset further along,
/// and asks again.
const SCAN_BUDGET: u64 = 16 * 1024 * 1024;
/// Read size when walking a file backwards.
const BLOCK: u64 = 64 * 1024;
/// Text returned per record at most; the rest is summarised.
const MAX_RECORD_TEXT: usize = 16 * 1024;
/// Download chunk size.
const DOWNLOAD_CHUNK: usize = 64 * 1024;

const LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

// ── Listing ───────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub(super) struct LogFiles {
    /// Whether this instance writes log files at all.
    writing: bool,
    dir: Option<String>,
    /// Newest first.
    files: Vec<LogFileDto>,
}

#[derive(Debug, Serialize)]
struct LogFileDto {
    name: String,
    size: u64,
    modified_unix_ms: Option<u64>,
    /// The file this process is writing to right now; it still grows.
    current: bool,
}

pub(super) async fn api_log_files(State(state): State<AdminState>) -> Json<LogFiles> {
    let opts = &state.opts;
    let Some(dir) = opts.log_dir.clone() else {
        return Json(LogFiles { writing: false, dir: None, files: Vec::new() });
    };
    let stem = opts.instance.clone();
    let writing = opts.log_file;

    let files = tokio::task::spawn_blocking(move || {
        instance::log_files(&dir, &stem)
            .into_iter()
            .enumerate()
            .filter_map(|(idx, path)| {
                let meta = path.metadata().ok()?;
                Some(LogFileDto {
                    name: path.file_name()?.to_str()?.to_string(),
                    size: meta.len(),
                    modified_unix_ms: meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64),
                    // Newest first, and the writer always holds the newest.
                    current: writing && idx == 0,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default();

    Json(LogFiles {
        writing,
        dir: opts.log_dir.as_ref().map(|d| d.display().to_string()),
        files,
    })
}

/// The path of one of this instance's log files, by name.
///
/// The name is looked up among the files the listing would show rather than
/// joined onto the directory, so no spelling of it — `..`, an absolute path,
/// another instance's file — reaches anything else.
fn resolve(state: &AdminState, name: &str) -> Result<PathBuf, ApiError> {
    let not_found = || ApiError::new(StatusCode::NOT_FOUND, "no such log file");
    let dir = state.opts.log_dir.as_deref().ok_or_else(not_found)?;
    instance::log_files(dir, &state.opts.instance)
        .into_iter()
        .find(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
        .ok_or_else(not_found)
}

// ── Paging ────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
pub(super) struct PageQuery {
    /// Read the records that end at or before this offset, newest last.
    before: Option<u64>,
    /// Read the records that start at or after this offset. Ignored when
    /// `before` is given; with neither, the page is the end of the file.
    after: Option<u64>,
    /// Lowest level shown. Records without a level of their own are always
    /// shown: what they are is unknown, so hiding them could hide an error.
    level: Option<String>,
    /// Case-insensitive substring the record must contain.
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Serialize, PartialEq)]
pub(super) struct LogPage {
    /// The file's size when this page was read; the current file grows.
    size: u64,
    /// Everything in `start..end` was read; `records` are the ones that matched.
    start: u64,
    end: u64,
    records: Vec<RecordDto>,
}

#[derive(Debug, Serialize, PartialEq)]
struct RecordDto {
    offset: u64,
    level: Option<&'static str>,
    text: String,
}

pub(super) async fn api_log_file_page(
    State(state): State<AdminState>,
    Path(name): Path<String>,
    Query(query): Query<PageQuery>,
) -> Result<Json<LogPage>, ApiError> {
    let path = resolve(&state, &name)?;
    let filter = Filter::new(query.level.as_deref(), query.q.as_deref());
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

    let page = tokio::task::spawn_blocking(move || match query.before {
        Some(before) => read_backward(&path, Some(before), &filter, limit, SCAN_BUDGET),
        None => match query.after {
            Some(after) => read_forward(&path, after, &filter, limit, SCAN_BUDGET),
            None => read_backward(&path, None, &filter, limit, SCAN_BUDGET),
        },
    })
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot read {name}: {e}")))?;

    Ok(Json(page))
}

/// The whole file, streamed, for reading in something better suited to it.
pub(super) async fn api_log_file_download(
    State(state): State<AdminState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let path = resolve(&state, &name)?;
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("cannot open {name}: {e}")))?;

    let chunks = stream::unfold(file, |mut file| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; DOWNLOAD_CHUNK];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, io::Error>(buf), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });

    // `resolve` only returns names the gateway minted — digits, `_` and the
    // config file's stem — but a stem is operator-chosen, so the header value
    // is still checked rather than assumed.
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"));

    Ok((
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        Body::from_stream(chunks),
    )
        .into_response())
}

// ── Records ───────────────────────────────────────────────────────────────────

struct Filter {
    /// Index into [`LEVELS`].
    min_level: usize,
    /// Lower-cased.
    needle: Option<String>,
}

impl Filter {
    fn new(level: Option<&str>, q: Option<&str>) -> Self {
        Self {
            min_level: level
                .and_then(|l| LEVELS.iter().position(|x| x.eq_ignore_ascii_case(l)))
                .unwrap_or(0),
            needle: q.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase),
        }
    }

    fn accepts(&self, level: Option<&'static str>, text: &str) -> bool {
        let level_ok = level
            .and_then(|l| LEVELS.iter().position(|x| *x == l))
            .is_none_or(|l| l >= self.min_level);
        level_ok && self.needle.as_ref().is_none_or(|n| text.to_lowercase().contains(n))
    }
}

/// The level of a line that starts a record, or `None` for a continuation.
///
/// A record starts with the timestamp `init_logging` configures —
/// `2026-09-30T10:00:00.123456+02:00  INFO ThreadId(03) target: message` — so
/// a line starts one when it opens with a date and a `T`.
fn record_level(line: &[u8]) -> Option<Option<&'static str>> {
    let is_date = line.len() >= 11
        && line[..4].iter().all(u8::is_ascii_digit)
        && line[4] == b'-'
        && line[7] == b'-'
        && line[10] == b'T';
    if !is_date {
        return None;
    }
    let level = line
        .split(|b| b.is_ascii_whitespace())
        .filter(|w| !w.is_empty())
        .nth(1)
        .and_then(|w| LEVELS.iter().find(|l| l.as_bytes().eq_ignore_ascii_case(w)).copied());
    Some(level)
}

/// Lines `(offset, bytes)` in file order into one record.
fn make_record(lines: &[(u64, Vec<u8>)], filter: &Filter) -> Option<RecordDto> {
    let (offset, first) = lines.first()?;
    let level = record_level(first).flatten();

    let mut bytes = Vec::new();
    for (_, line) in lines {
        bytes.extend_from_slice(line);
    }
    while bytes.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        bytes.pop();
    }

    // Lossy: a file cut by a crash can end inside a UTF-8 sequence, and one
    // bad byte must not cost the page every other record.
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if !filter.accepts(level, &text) {
        return None;
    }
    if text.len() > MAX_RECORD_TEXT {
        let cut = (0..=MAX_RECORD_TEXT).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
        let rest = text.len() - cut;
        text.truncate(cut);
        text.push_str(&format!(" … [{rest} more bytes — download the file for all of it]"));
    }
    Some(RecordDto { offset: *offset, level, text })
}

/// Records starting at `after`, oldest first.
///
/// `after` is expected to be a record boundary — an offset a previous page
/// reported. One that is not simply makes the first record start mid-line.
fn read_forward(
    path: &FsPath,
    after: u64,
    filter: &Filter,
    limit: usize,
    budget: u64,
) -> io::Result<LogPage> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let start = after.min(size);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);

    let mut records = Vec::new();
    let mut pending: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut pos = start;

    loop {
        let mut line = Vec::new();
        let n = reader.read_until(b'\n', &mut line)? as u64;
        let at_eof = n == 0;
        let starts_record = !at_eof && record_level(&line).is_some();

        // A record ends where the next one starts, or at the end of the file.
        if (at_eof || starts_record) && !pending.is_empty() {
            records.extend(make_record(&pending, filter));
            pending.clear();
            let consumed = pos - start;
            if !at_eof && (records.len() >= limit || consumed >= budget) {
                return Ok(LogPage { size, start, end: pos, records });
            }
        }
        if at_eof {
            return Ok(LogPage { size, start, end: pos, records });
        }

        // A record longer than the whole budget still has to end somewhere,
        // or the page could never move past it.
        if !starts_record && pos - start >= budget && !pending.is_empty() {
            records.extend(make_record(&pending, filter));
            pending.clear();
            return Ok(LogPage { size, start, end: pos, records });
        }

        pending.push((pos, line));
        pos += n;
    }
}

/// Records ending at or before `before` (the end of the file when `None`),
/// returned oldest first.
///
/// Walks the file backwards a block at a time. Lines arrive newest first, so a
/// record's continuation lines are seen before the line that starts it and are
/// held until it arrives.
fn read_backward(
    path: &FsPath,
    before: Option<u64>,
    filter: &Filter,
    limit: usize,
    budget: u64,
) -> io::Result<LogPage> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let end = before.unwrap_or(size).min(size);
    let mut lines = ReverseLines { file: &mut file, pos: end, buf: Vec::new() };

    let mut records = Vec::new();
    // Newest first, as read.
    let mut pending: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut start = end;

    while let Some((offset, line)) = lines.next_line()? {
        let starts_record = record_level(&line).is_some();
        pending.push((offset, line));

        let oversized = end - offset >= budget;
        if starts_record || oversized {
            pending.reverse();
            records.extend(make_record(&pending, filter));
            pending.clear();
            start = offset;
            if records.len() >= limit || end - start >= budget {
                break;
            }
        }
    }
    // The file begins with continuation lines: a file whose first record was
    // cut off, or one some other program wrote.
    if !pending.is_empty() && lines.pos == 0 && lines.buf.is_empty() {
        pending.reverse();
        start = pending[0].0;
        records.extend(make_record(&pending, filter));
    }

    records.reverse();
    Ok(LogPage { size, start, end, records })
}

/// A file's lines, last first, each with its offset and its trailing newline.
struct ReverseLines<'a> {
    file: &'a mut File,
    /// Offset of `buf[0]`; everything before it is unread.
    pos: u64,
    /// Read but not yet returned.
    buf: Vec<u8>,
}

impl ReverseLines<'_> {
    fn next_line(&mut self) -> io::Result<Option<(u64, Vec<u8>)>> {
        loop {
            // The newline ending the line before the last one in `buf`. The
            // final byte is excluded: it is the last line's own terminator.
            let search = &self.buf[..self.buf.len().saturating_sub(1)];
            if let Some(nl) = search.iter().rposition(|b| *b == b'\n') {
                let line = self.buf.split_off(nl + 1);
                return Ok(Some((self.pos + nl as u64 + 1, line)));
            }
            if self.pos == 0 {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Ok(Some((0, std::mem::take(&mut self.buf))));
            }

            let read_from = self.pos.saturating_sub(BLOCK);
            let mut block = vec![0u8; (self.pos - read_from) as usize];
            self.file.seek(SeekFrom::Start(read_from))?;
            self.file.read_exact(&mut block)?;
            block.extend_from_slice(&self.buf);
            self.buf = block;
            self.pos = read_from;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn line(n: u32, level: &str) -> String {
        format!("2026-09-30T10:00:{:02}.000000+02:00  {level} ThreadId(01) gw: message {n}\n", n % 60)
    }

    fn file_with(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("20260930_100000_gw.log");
        File::create(&path).unwrap().write_all(content.as_bytes()).unwrap();
        (dir, path)
    }

    fn all() -> Filter {
        Filter::new(None, None)
    }

    fn numbers(page: &LogPage) -> Vec<u32> {
        page.records
            .iter()
            .map(|r| r.text.lines().next().unwrap().rsplit(' ').next().unwrap().parse().unwrap())
            .collect()
    }

    fn ten() -> String {
        (0..10).map(|n| line(n, if n % 3 == 0 { "WARN" } else { "INFO" })).collect()
    }

    #[test]
    fn the_default_page_is_the_end_of_the_file() {
        let (_dir, path) = file_with(&ten());
        let page = read_backward(&path, None, &all(), 4, SCAN_BUDGET).unwrap();
        assert_eq!(numbers(&page), [6, 7, 8, 9]);
        assert_eq!(page.end, page.size);
        assert_eq!(page.records[0].offset, page.start);
        assert_eq!(page.records[0].level, Some("warn"));
        assert_eq!(page.records[1].level, Some("info"));
    }

    #[test]
    fn paging_backwards_then_forwards_covers_every_record_once() {
        let (_dir, path) = file_with(&ten());
        let mut seen = Vec::new();
        let mut before = None;
        loop {
            let page = read_backward(&path, before, &all(), 3, SCAN_BUDGET).unwrap();
            seen.splice(0..0, numbers(&page));
            if page.start == 0 {
                break;
            }
            before = Some(page.start);
        }
        assert_eq!(seen, (0..10).collect::<Vec<_>>());

        let mut seen = Vec::new();
        let mut after = 0;
        loop {
            let page = read_forward(&path, after, &all(), 3, SCAN_BUDGET).unwrap();
            seen.extend(numbers(&page));
            if page.end == page.size {
                break;
            }
            after = page.end;
        }
        assert_eq!(seen, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn continuation_lines_stay_with_their_record() {
        let content = format!("{}{}  at frame 1\n  at frame 2\n{}", line(1, "INFO"), line(2, "ERROR"), line(3, "INFO"));
        let (_dir, path) = file_with(&content);

        for page in [
            read_backward(&path, None, &Filter::new(Some("error"), None), 10, SCAN_BUDGET).unwrap(),
            read_forward(&path, 0, &Filter::new(Some("error"), None), 10, SCAN_BUDGET).unwrap(),
        ] {
            assert_eq!(page.records.len(), 1);
            assert_eq!(page.records[0].level, Some("error"));
            assert!(page.records[0].text.ends_with("at frame 2"), "{:?}", page.records[0].text);
        }

        // A page boundary never falls between a record and its continuation.
        let newest = read_backward(&path, None, &all(), 2, SCAN_BUDGET).unwrap();
        assert_eq!(numbers(&newest), [2, 3]);
        let older = read_backward(&path, Some(newest.start), &all(), 2, SCAN_BUDGET).unwrap();
        assert_eq!(numbers(&older), [1]);
    }

    #[test]
    fn filters_match_level_and_text() {
        let (_dir, path) = file_with(&ten());
        let warn = read_backward(&path, None, &Filter::new(Some("warn"), None), 100, SCAN_BUDGET).unwrap();
        assert_eq!(numbers(&warn), [0, 3, 6, 9]);
        let text = read_forward(&path, 0, &Filter::new(None, Some("MESSAGE 7")), 100, SCAN_BUDGET).unwrap();
        assert_eq!(numbers(&text), [7]);
    }

    #[test]
    fn the_budget_bounds_a_page_that_matches_nothing() {
        let (_dir, path) = file_with(&ten());
        let budget = line(0, "INFO").len() as u64 * 3;
        let none = Filter::new(None, Some("absent"));

        let page = read_backward(&path, None, &none, 100, budget).unwrap();
        assert!(page.records.is_empty());
        assert!(page.start > 0, "stopped early, and says where");

        let page = read_forward(&path, 0, &none, 100, budget).unwrap();
        assert!(page.records.is_empty());
        assert!(page.end < page.size);
    }

    #[test]
    fn a_file_without_timestamps_still_pages() {
        let (_dir, path) = file_with("plain one\nplain two\nplain three");
        let page = read_backward(&path, None, &all(), 10, SCAN_BUDGET).unwrap();
        assert_eq!(page.start, 0);
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].level, None);
        assert_eq!(page.records[0].text, "plain one\nplain two\nplain three");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_routes_serve_only_this_instances_files() {
        use super::super::sop_class_routes::tests::{gateway, request, serve_with_log_dir};

        // The test server's instance is called `test`; `other` shares its folder.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("20260930_100000_test.log"), ten()).unwrap();
        std::fs::write(dir.path().join("20260930_100000_other.log"), "").unwrap();
        let addr = serve_with_log_dir(gateway(), Vec::new(), Some(dir.path().to_path_buf())).await;

        let (status, body) = request(addr, "GET", "/api/log-files", None, "").await;
        assert_eq!(status, 200, "{body}");
        let listing: serde_json::Value = serde_json::from_str(&body).unwrap();
        let files = listing["files"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["name"], "20260930_100000_test.log");
        assert_eq!(files[0]["current"], true);

        let (status, body) = request(addr, "GET", "/api/log-files/20260930_100000_test.log?limit=2", None, "").await;
        assert_eq!(status, 200, "{body}");
        let page: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(page["records"].as_array().unwrap().len(), 2);

        let (status, body) = request(addr, "GET", "/api/log-files/20260930_100000_test.log/download", None, "").await;
        assert_eq!(status, 200);
        // Streamed, so chunked: the file is in there between chunk headers.
        assert!(body.contains(&ten()), "{body}");

        for name in ["20260930_100000_other.log", "..%2Fsecret.log", "missing.log"] {
            let (status, _) = request(addr, "GET", &format!("/api/log-files/{name}"), None, "").await;
            assert_eq!(status, 404, "{name}");
        }
    }

    #[test]
    fn a_long_record_is_cut() {
        let content = format!("{}{}\n", line(1, "INFO").trim_end(), "x".repeat(MAX_RECORD_TEXT * 2));
        let (_dir, path) = file_with(&content);
        let page = read_forward(&path, 0, &all(), 10, SCAN_BUDGET).unwrap();
        assert!(page.records[0].text.len() < MAX_RECORD_TEXT + 100);
        assert!(page.records[0].text.contains("more bytes"));
    }
}
