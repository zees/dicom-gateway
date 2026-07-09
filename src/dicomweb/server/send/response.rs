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
//! Serialization of `SendResult` to `application/dicom+json` per
//! Supplement 248, Annex @, Table @.1-1.
//!
//! Status codes mirror C-MOVE (PS3.4 Table C.4-2):
//!   Pending  = 0xFF00
//!   Success  = 0x0000
//!   Warning  = 0xB000
//!   Failure  = 0xA702

use serde_json::{json, Value};

use crate::backend::{SendResult, SendStatus};

/// Serialize `SendResult` to the DICOM JSON object required by Annex @.
///
/// Tags used (Group 0000, permitted by Annex @ note):
///   (0000,0900) Status
///   (0000,1020) NumberOfRemainingSuboperations  — 1C: required when Pending
///   (0000,1021) NumberOfCompletedSuboperations
///   (0000,1022) NumberOfFailedSuboperations
///   (0000,1023) NumberOfWarningSuboperations
///   (0008,0058) FailedSOPInstanceUIDList        — 1C: required when not Pending and failed > 0
pub fn send_result_to_dicom_json(r: &SendResult) -> Value {
    let status_code: u16 = match r.status {
        SendStatus::Pending  => 0xFF00,
        SendStatus::Success  => 0x0000,
        SendStatus::Warning  => 0xB000,
        SendStatus::Failure  => 0xA702,
    };

    let mut obj = json!({
        "00000900": { "vr": "US", "Value": [status_code] },
        "00001021": { "vr": "US", "Value": [r.completed] },
        "00001022": { "vr": "US", "Value": [r.failed] },
        "00001023": { "vr": "US", "Value": [r.warning] },
    });

    // Remaining is only required when Pending but safe to include always.
    if r.status == SendStatus::Pending || r.remaining > 0 {
        obj["00001020"] = json!({ "vr": "US", "Value": [r.remaining] });
    }

    // Failed SOP UID list: required when terminal and at least one failure.
    if r.status != SendStatus::Pending && !r.failed_uids.is_empty() {
        let uids: Vec<Value> = r.failed_uids.iter().map(|u| json!(u)).collect();
        obj["00080058"] = json!({ "vr": "UI", "Value": uids });
    }

    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SendStatus;

    fn get_u16(v: &Value, tag: &str) -> u16 {
        v[tag]["Value"][0].as_u64().unwrap() as u16
    }

    #[test]
    fn pending_status_code() {
        let r = SendResult { status: SendStatus::Pending, remaining: 5, completed: 2, ..Default::default() };
        let v = send_result_to_dicom_json(&r);
        assert_eq!(get_u16(&v, "00000900"), 0xFF00);
        assert_eq!(get_u16(&v, "00001020"), 5);
        assert_eq!(get_u16(&v, "00001021"), 2);
    }

    #[test]
    fn success_status_code() {
        let r = SendResult { status: SendStatus::Success, completed: 10, ..Default::default() };
        let v = send_result_to_dicom_json(&r);
        assert_eq!(get_u16(&v, "00000900"), 0x0000);
        assert!(v.get("00001020").is_none());
    }

    #[test]
    fn warning_status_code() {
        let r = SendResult { status: SendStatus::Warning, completed: 3, warning: 1, ..Default::default() };
        let v = send_result_to_dicom_json(&r);
        assert_eq!(get_u16(&v, "00000900"), 0xB000);
    }

    #[test]
    fn failure_includes_failed_uids() {
        let r = SendResult {
            status: SendStatus::Failure,
            failed: 2,
            failed_uids: vec!["1.2.3".to_string(), "1.2.4".to_string()],
            ..Default::default()
        };
        let v = send_result_to_dicom_json(&r);
        assert_eq!(get_u16(&v, "00000900"), 0xA702);
        let uids = v["00080058"]["Value"].as_array().unwrap();
        assert_eq!(uids.len(), 2);
    }
}
