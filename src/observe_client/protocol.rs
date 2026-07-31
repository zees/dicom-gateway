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
//! Newline-delimited JSON request/response protocol for the observe endpoint.

use serde::{Deserialize, Serialize};

use crate::snapshot::{Hello, Snapshot};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    /// Identity and static configuration.  Must be the first request.
    Hello { proto: u32 },
    /// Live counters and everything newer than the given sequence numbers.
    Poll {
        #[serde(default)]
        since_log_seq: u64,
        #[serde(default)]
        since_xfer_seq: u64,
    },
    /// FHIR subscriptions held by the archive backend.
    ListSubscriptions,
    /// Remove a FHIR subscription.  Requires `[observe] allow_control`.
    DeleteSubscription { id: String },
}

/// Mirrors the archive backend's `SubscriptionRow` so the attached TUI can
/// render the subscriptions dialog exactly as the in-process one does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubscriptionDto {
    pub id: String,
    pub status: String,
    pub criteria: String,
    pub reason: String,
    pub endpoint: String,
    pub payload_type: String,
    /// JSON array of "Name: Value" strings.
    pub headers: String,
    pub created_at: i64,
    pub error_message: Option<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Response {
    Hello(Box<Hello>),
    Snapshot(Box<Snapshot>),
    // A struct variant, not `Subscriptions(Vec<…>)`: serde's internally-tagged
    // representation cannot serialize a newtype variant wrapping a sequence,
    // and fails at run time rather than compile time.
    Subscriptions { items: Vec<SubscriptionDto> },
    Ok,
    Error { message: String },
}

impl Response {
    pub fn error(message: impl Into<String>) -> Self {
        Response::Error { message: message.into() }
    }
}
