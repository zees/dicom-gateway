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
//! Minimal FHIR R4 resource types for Patient and ImagingStudy serialisation.

use serde::{Deserialize, Serialize};

// ── Shared primitives ─────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct Identifier {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Reference {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// FHIR Coding — system + code, optionally display.
#[derive(Serialize, Deserialize, Clone)]
pub struct Coding {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

// ── Patient ───────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct HumanName {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub given: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub prefix: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub suffix: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Patient {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    pub id: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub identifier: Vec<Identifier>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub name: Vec<HumanName>,
    #[serde(rename = "birthDate", skip_serializing_if = "Option::is_none")]
    pub birth_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gender: Option<String>,
}

impl Patient {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            resource_type: "Patient".into(),
            id: id.into(),
            identifier: vec![],
            name: vec![],
            birth_date: None,
            gender: None,
        }
    }
}

// ── ImagingStudy ──────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct ImagingStudyInstance {
    pub uid: String,
    #[serde(rename = "sopClass")]
    pub sop_class: Coding,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ImagingStudySeries {
    pub uid: String,
    pub modality: Coding,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "numberOfInstances", skip_serializing_if = "Option::is_none")]
    pub number_of_instances: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub instance: Vec<ImagingStudyInstance>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ImagingStudy {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    pub id: String,
    pub status: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub identifier: Vec<Identifier>,
    pub subject: Reference,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(rename = "numberOfSeries", skip_serializing_if = "Option::is_none")]
    pub number_of_series: Option<u32>,
    #[serde(rename = "numberOfInstances", skip_serializing_if = "Option::is_none")]
    pub number_of_instances: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub endpoint: Vec<Reference>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub series: Vec<ImagingStudySeries>,
}

impl ImagingStudy {
    pub fn new(id: impl Into<String>, patient_fhir_id: &str) -> Self {
        Self {
            resource_type: "ImagingStudy".into(),
            id: id.into(),
            status: "available".into(),
            identifier: vec![],
            subject: Reference {
                reference: Some(format!("Patient/{patient_fhir_id}")),
            },
            started: None,
            number_of_series: None,
            number_of_instances: None,
            endpoint: vec![],
            series: vec![],
        }
    }
}

// ── OperationOutcome ─────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct OperationOutcomeIssue {
    pub severity: String,
    pub code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct OperationOutcome {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    pub issue: Vec<OperationOutcomeIssue>,
}

impl OperationOutcome {
    /// Build an `error`-severity OperationOutcome carrying a single issue.
    pub fn error(code: &str, diagnostics: impl Into<String>) -> Self {
        Self {
            resource_type: "OperationOutcome".into(),
            issue: vec![OperationOutcomeIssue {
                severity: "error".into(),
                code: code.into(),
                diagnostics: Some(diagnostics.into()),
            }],
        }
    }
}

// ── Subscription ─────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone)]
pub struct SubscriptionChannel {
    #[serde(rename = "type")]
    pub channel_type: String,
    pub endpoint: String,
    /// MIME type of the notification body. Optional per FHIR R4 (0..1) —
    /// absent means the rest-hook POST carries no body.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub payload: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub header: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Subscription {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub status: String,
    pub reason: String,
    pub criteria: String,
    pub channel: SubscriptionChannel,
}

// ── Notification Bundle (rest-hook payload) ───────────────────────────────────

#[derive(Serialize)]
pub struct BundleEntryRequest {
    pub method: String,
    pub url: String,
}

#[derive(Serialize)]
pub struct HistoryBundleEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource: Option<serde_json::Value>,
    pub request: BundleEntryRequest,
}

#[derive(Serialize)]
pub struct HistoryBundle {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    #[serde(rename = "type")]
    pub bundle_type: String,
    pub entry: Vec<HistoryBundleEntry>,
}

impl HistoryBundle {
    pub fn for_resource(
        res_type: &str,
        res_id: &str,
        resource: serde_json::Value,
    ) -> Self {
        Self {
            resource_type: "Bundle".into(),
            bundle_type: "history".into(),
            entry: vec![HistoryBundleEntry {
                resource: Some(resource),
                request: BundleEntryRequest {
                    method: "PUT".into(),
                    url: format!("{res_type}/{res_id}"),
                },
            }],
        }
    }
}

// ── Bundle ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct BundleEntrySearch {
    pub mode: String,
}

#[derive(Serialize)]
pub struct BundleEntry {
    #[serde(rename = "fullUrl", skip_serializing_if = "Option::is_none")]
    pub full_url: Option<String>,
    pub resource: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<BundleEntrySearch>,
}

#[derive(Serialize)]
pub struct Bundle {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    #[serde(rename = "type")]
    pub bundle_type: String,
    /// Count of primary match entries only (excludes _include entries).
    pub total: u32,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub entry: Vec<BundleEntry>,
}

impl Bundle {
    pub fn searchset(entries: Vec<serde_json::Value>) -> Self {
        let total = entries.len() as u32;
        Self {
            resource_type: "Bundle".into(),
            bundle_type: "searchset".into(),
            total,
            entry: entries
                .into_iter()
                .map(|r| BundleEntry {
                    full_url: None,
                    resource: r,
                    search: Some(BundleEntrySearch { mode: "match".into() }),
                })
                .collect(),
        }
    }

    /// Build a searchset Bundle with primary match entries plus _include entries.
    /// `total` reflects only the match count per the FHIR spec.
    pub fn searchset_with_includes(
        matches: Vec<serde_json::Value>,
        includes: Vec<serde_json::Value>,
    ) -> Self {
        let total = matches.len() as u32;
        let entry = matches
            .into_iter()
            .map(|r| BundleEntry {
                full_url: None,
                resource: r,
                search: Some(BundleEntrySearch { mode: "match".into() }),
            })
            .chain(includes.into_iter().map(|r| BundleEntry {
                full_url: None,
                resource: r,
                search: Some(BundleEntrySearch { mode: "include".into() }),
            }))
            .collect();
        Self {
            resource_type: "Bundle".into(),
            bundle_type: "searchset".into(),
            total,
            entry,
        }
    }
}

// ── CapabilityStatement ───────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct CapabilityStatementSoftware {
    pub name: String,
    pub version: String,
}

#[derive(Serialize)]
pub struct CapabilityStatementInteraction {
    pub code: String,
}

#[derive(Serialize)]
pub struct CapabilityStatementSearchParam {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
}

impl CapabilityStatementSearchParam {
    fn new(name: &str, param_type: &str, doc: &str) -> Self {
        Self {
            name: name.into(),
            param_type: param_type.into(),
            documentation: Some(doc.into()),
        }
    }
}

#[derive(Serialize)]
pub struct CapabilityStatementResource {
    #[serde(rename = "type")]
    pub resource_type: String,
    pub interaction: Vec<CapabilityStatementInteraction>,
    #[serde(rename = "conditionalCreate", skip_serializing_if = "Option::is_none")]
    pub conditional_create: Option<bool>,
    #[serde(rename = "searchInclude", skip_serializing_if = "Vec::is_empty", default)]
    pub search_include: Vec<String>,
    #[serde(rename = "searchParam", skip_serializing_if = "Vec::is_empty", default)]
    pub search_param: Vec<CapabilityStatementSearchParam>,
}

#[derive(Serialize)]
pub struct CapabilityStatementRest {
    pub mode: String,
    pub resource: Vec<CapabilityStatementResource>,
}

#[derive(Serialize)]
pub struct CapabilityStatement {
    #[serde(rename = "resourceType")]
    pub resource_type: String,
    /// SHALL: date the capability statement was last changed (ISO 8601 dateTime).
    pub date: String,
    /// SHALL: "instance" for a live running server.
    pub kind: String,
    /// SHOULD: software name and version.
    pub software: CapabilityStatementSoftware,
    pub status: String,
    #[serde(rename = "fhirVersion")]
    pub fhir_version: String,
    pub format: Vec<String>,
    pub rest: Vec<CapabilityStatementRest>,
}

impl Default for CapabilityStatement {
    fn default() -> Self {
        let interaction = |codes: &[&str]| -> Vec<CapabilityStatementInteraction> {
            codes.iter().map(|c| CapabilityStatementInteraction { code: c.to_string() }).collect()
        };
        // RFC 3339 timestamp of the current instant, used as the capability date.
        let date = {
            use std::time::{SystemTime, UNIX_EPOCH};
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let (y, mo, d, h, mi, s) = epoch_to_parts(secs);
            format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
        };
        Self {
            resource_type: "CapabilityStatement".into(),
            date,
            kind: "instance".into(),
            software: CapabilityStatementSoftware {
                name: "dicom-gateway".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            status: "active".into(),
            fhir_version: "4.0.1".into(),
            format: vec!["application/fhir+json".into()],
            rest: vec![CapabilityStatementRest {
                mode: "server".into(),
                resource: vec![
                    CapabilityStatementResource {
                        resource_type: "Patient".into(),
                        interaction: interaction(&["read", "search-type"]),
                        conditional_create: None,
                        search_include: vec![],
                        search_param: vec![
                            CapabilityStatementSearchParam::new("_id",        "token",  "Logical id of the resource"),
                            CapabilityStatementSearchParam::new("identifier", "token",  "DICOM patient ID (system urn:dicom:patient-id)"),
                            CapabilityStatementSearchParam::new("name",       "string", "Patient name, matched with SQL LIKE"),
                            CapabilityStatementSearchParam::new("birthdate",  "date",   "Patient birth date in YYYY-MM-DD format"),
                        ],
                    },
                    CapabilityStatementResource {
                        resource_type: "ImagingStudy".into(),
                        interaction: interaction(&["read", "search-type"]),
                        conditional_create: None,
                        search_include: vec![
                            "ImagingStudy:patient".into(),
                            "ImagingStudy:subject".into(),
                        ],
                        search_param: vec![
                            CapabilityStatementSearchParam::new("_id",        "token",     "Logical id — equals the DICOM StudyInstanceUID"),
                            CapabilityStatementSearchParam::new("patient",    "reference", "The subject of the study (Patient reference or FHIR id)"),
                            CapabilityStatementSearchParam::new("subject",    "reference", "Alias for patient"),
                            CapabilityStatementSearchParam::new("identifier", "token",     "Study identifier — urn:oid:<StudyUID> or urn:dicom:uid|<StudyUID>"),
                            CapabilityStatementSearchParam::new("modality",   "token",     "Series modality code (matches any series in the study)"),
                        ],
                    },
                    CapabilityStatementResource {
                        resource_type: "Subscription".into(),
                        interaction: interaction(&["read", "create", "delete", "search-type"]),
                        conditional_create: Some(true),
                        search_include: vec![],
                        search_param: vec![
                            CapabilityStatementSearchParam::new("_id",      "token",  "Logical id of the subscription"),
                            CapabilityStatementSearchParam::new("criteria", "string", "FHIR search criteria string, e.g. ImagingStudy?patient=P001"),
                            CapabilityStatementSearchParam::new("status",   "token",  "active | error | off | requested"),
                            CapabilityStatementSearchParam::new("url",      "uri",    "The rest-hook channel endpoint (channel.endpoint)"),
                            CapabilityStatementSearchParam::new("payload",  "token",  "The channel payload MIME type (channel.payload)"),
                            CapabilityStatementSearchParam::new("type",     "token",  "The channel type — always rest-hook"),
                        ],
                    },
                ],
            }],
        }
    }
}

/// Convert a Unix timestamp (seconds) to (year, month, day, hour, min, sec).
/// Handles leap years correctly without pulling in the full `time` crate API.
fn epoch_to_parts(secs: u64) -> (u32, u32, u32, u32, u32, u32) {
    let s = (secs % 60) as u32;
    let m = ((secs / 60) % 60) as u32;
    let h = ((secs / 3600) % 24) as u32;
    let mut days = (secs / 86400) as u32;
    // Epoch is Thursday 1970-01-01
    let mut year = 1970u32;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days < dy { break; }
        days -= dy;
        year += 1;
    }
    let months = if is_leap(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut month = 1u32;
    for &dm in &months {
        if days < dm { break; }
        days -= dm;
        month += 1;
    }
    (year, month, days + 1, h, m, s)
}

fn is_leap(y: u32) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}
