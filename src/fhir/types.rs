/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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

// ── Bundle ────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct BundleEntrySearch {
    pub mode: String,
}

#[derive(Serialize)]
pub struct BundleEntry {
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
                resource: r,
                search: Some(BundleEntrySearch { mode: "match".into() }),
            })
            .chain(includes.into_iter().map(|r| BundleEntry {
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
pub struct CapabilityStatementInteraction {
    pub code: String,
}

#[derive(Serialize)]
pub struct CapabilityStatementResource {
    #[serde(rename = "type")]
    pub resource_type: String,
    pub interaction: Vec<CapabilityStatementInteraction>,
    #[serde(rename = "searchInclude", skip_serializing_if = "Vec::is_empty", default)]
    pub search_include: Vec<String>,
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
        Self {
            resource_type: "CapabilityStatement".into(),
            status: "active".into(),
            fhir_version: "4.0.1".into(),
            format: vec!["application/fhir+json".into()],
            rest: vec![CapabilityStatementRest {
                mode: "server".into(),
                resource: vec![
                    CapabilityStatementResource {
                        resource_type: "Patient".into(),
                        interaction: interaction(&["read", "search-type"]),
                        search_include: vec![],
                    },
                    CapabilityStatementResource {
                        resource_type: "ImagingStudy".into(),
                        interaction: interaction(&["read", "search-type"]),
                        search_include: vec![
                            "ImagingStudy:patient".into(),
                            "ImagingStudy:subject".into(),
                        ],
                    },
                ],
            }],
        }
    }
}
