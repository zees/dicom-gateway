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
//! IHE ATNA audit trail (plan 43).
//!
//! Audit records do not go through `tracing`: they must not be filtered by
//! `RUST_LOG` or rotated away with the log files. Call sites build an
//! [`AuditEvent`] (or collect one in an [`AuditScope`]) and hand it to an
//! [`AuditSink`], which never blocks. [`encode`] turns an event into the
//! DICOM audit message of PS3.15 Annex A.5 and frames it for syslog.

pub mod context;
pub mod encode;
pub mod event;
// Search, verify and prune serve the admin page (plan 44 A4/A5); the TLS,
// UDP and FHIR transports the site-wide receiver (plan 44 parts B and C).
#[allow(dead_code, unused_imports)]
pub mod repo;
pub mod runtime;

pub use event::{
    Actor, AlertKind, AlertSubject, AuditScope, DataAction, Outcome, PatientRef, QueryPayload, ScopeTemplate,
};
// What the call sites' tests read back from a sink.
#[cfg(test)]
pub use event::{AuditEvent, AuditSink, EventKind, Leg, Requestor};
