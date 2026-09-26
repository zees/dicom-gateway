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
//! Inbound DICOMweb and FHIR requests, kept for the admin UI's Associations
//! tab.
//!
//! HTTP has no association, but its headers carry the same kind of
//! negotiation: `Accept` is what the client proposes, the response's
//! `Content-Type` what the gateway settled on. Only an allowlist of headers is
//! kept, never a credential, and query values only where they cannot identify
//! a patient.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

use super::state::CLOSED_ASSOC_RETENTION;

/// How long a finished request stays listed, as for a closed association.
pub const FINISHED_REQUEST_RETENTION: Duration = CLOSED_ASSOC_RETENTION;

/// A viewer opening a study sends hundreds of requests; past this the oldest
/// are dropped, finished or not.
const MAX_REQUESTS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpRequestEnd {
    /// The whole response body went out.
    Complete,
    /// The client left before the response was complete.
    Aborted,
    /// The response body failed while streaming.
    Failed,
}

/// What the middleware knows about a request when it arrives.
#[derive(Debug)]
pub struct NewHttpRequest {
    pub method:          String,
    pub version:         &'static str,
    pub path:            String,
    /// Names in order; a value only where it is on the allowlist.
    pub query:           Vec<(String, Option<String>)>,
    /// The operation, e.g. `WADO-RS instance`.
    pub kind:            &'static str,
    pub peer_addr:       String,
    /// The `Authorization` scheme, e.g. `Bearer`; the credential is never kept.
    pub authorization:   Option<String>,
    pub request_headers: Vec<(&'static str, String)>,
}

#[derive(Debug)]
pub struct HttpRequestRecord {
    pub id:               u64,
    pub request:          NewHttpRequest,
    pub started:          Instant,
    /// When the response headers were ready; `None` while the handler runs.
    pub responded:        Option<Instant>,
    pub status:           Option<u16>,
    pub response_headers: Vec<(&'static str, String)>,
    /// Response body bytes handed to the connection so far.
    pub bytes:            Arc<AtomicU64>,
    pub ended:            Option<(Instant, HttpRequestEnd)>,
}

impl HttpRequestRecord {
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }
}

/// Requests ordered by id, oldest first: ids are handed out under the lock.
#[derive(Default)]
pub struct HttpRequestLog {
    next_id: AtomicU64,
    entries: Mutex<VecDeque<HttpRequestRecord>>,
}

impl HttpRequestLog {
    /// Record an arriving request. Returns its id and the counter its response
    /// body adds to.
    pub fn start(&self, request: NewHttpRequest) -> (u64, Arc<AtomicU64>) {
        let bytes = Arc::new(AtomicU64::new(0));
        let mut entries = self.lock();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        if entries.len() >= MAX_REQUESTS {
            entries.pop_front();
        }
        entries.push_back(HttpRequestRecord {
            id,
            request,
            started: Instant::now(),
            responded: None,
            status: None,
            response_headers: Vec::new(),
            bytes: Arc::clone(&bytes),
            ended: None,
        });
        (id, bytes)
    }

    /// The handler has produced its response headers.
    pub fn responded(&self, id: u64, status: u16, headers: Vec<(&'static str, String)>) {
        self.update(id, |r| {
            r.responded = Some(Instant::now());
            r.status = Some(status);
            r.response_headers = headers;
        });
    }

    /// The response is over; a no-op for a request already dropped from the log.
    pub fn finish(&self, id: u64, end: HttpRequestEnd) {
        self.update(id, |r| {
            if r.ended.is_none() {
                r.ended = Some((Instant::now(), end));
            }
        });
    }

    /// The log, with requests finished longer than the retention ago dropped.
    pub fn lock_pruned(&self, now: Instant) -> MutexGuard<'_, VecDeque<HttpRequestRecord>> {
        let mut entries = self.lock();
        // Not just from the front: a long-running request there must not keep
        // finished ones behind it listed forever.
        entries.retain(|r| {
            r.ended
                .is_none_or(|(at, _)| now.saturating_duration_since(at) <= FINISHED_REQUEST_RETENTION)
        });
        entries
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut HttpRequestRecord)) {
        let mut entries = self.lock();
        if let Ok(pos) = entries.binary_search_by_key(&id, |r| r.id) {
            f(&mut entries[pos]);
        }
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<HttpRequestRecord>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(path: &str) -> NewHttpRequest {
        NewHttpRequest {
            method: "GET".to_string(),
            version: "HTTP/1.1",
            path: path.to_string(),
            query: Vec::new(),
            kind: "QIDO-RS studies",
            peer_addr: "127.0.0.1:50000".to_string(),
            authorization: None,
            request_headers: Vec::new(),
        }
    }

    #[test]
    fn a_request_is_updated_through_its_lifecycle() {
        let log = HttpRequestLog::default();
        let (id, bytes) = log.start(request("/dicomweb/studies"));
        log.responded(id, 200, vec![("content-type", "application/dicom+json".to_string())]);
        bytes.fetch_add(42, Ordering::Relaxed);
        log.finish(id, HttpRequestEnd::Complete);
        log.finish(id, HttpRequestEnd::Aborted);

        let entries = log.lock_pruned(Instant::now());
        let r = &entries[0];
        assert_eq!((r.status, r.bytes()), (Some(200), 42));
        assert_eq!(r.ended.map(|(_, end)| end), Some(HttpRequestEnd::Complete), "the first end sticks");
        assert_eq!(r.response_headers[0].0, "content-type");
    }

    #[test]
    fn the_log_is_capped_and_pruned() {
        let log = HttpRequestLog::default();
        let (first, _) = log.start(request("/first"));
        for _ in 0..MAX_REQUESTS {
            log.start(request("/x"));
        }
        // Evicted: finishing it is a no-op, not a panic.
        log.finish(first, HttpRequestEnd::Complete);
        assert_eq!(log.lock_pruned(Instant::now()).len(), MAX_REQUESTS);

        let (open, _) = log.start(request("/open"));
        let (done, _) = log.start(request("/done"));
        log.finish(done, HttpRequestEnd::Complete);
        let later = Instant::now() + FINISHED_REQUEST_RETENTION + Duration::from_secs(1);
        let entries = log.lock_pruned(later);
        let ids: Vec<u64> = entries.iter().map(|r| r.id).collect();
        assert!(ids.contains(&open), "an open request is never pruned");
        assert!(!ids.contains(&done));
    }
}
