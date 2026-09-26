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
//! An instance's content as rows of tag, name, VR, VM and value — what
//! `dcmdump` shows, for the archive browser.
//!
//! Built here rather than in the page because the names come from the DICOM
//! dictionary, which the gateway has and the browser does not, and because
//! pixel data and other bulk values are summarised rather than shipped.

use std::path::Path;

use anyhow::{bail, Context, Result};
use axum::{
    extract::{Path as UrlPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use dicom_core::{
    dictionary::{DataDictionary, DataDictionaryEntry},
    header::Header,
    value::{PrimitiveValue, Value},
    Tag, VR,
};
use dicom_dictionary_std::StandardDataDictionary;
use dicom_object::{InMemDicomObject, OpenFileOptions};
use serde::Serialize;
use tracing::warn;

use crate::archive::ArchiveStore;

use super::BrowserState;

/// Above this, a Part-10 file is read only up to its pixel data, and a legacy
/// bare dataset is not read at all: a multi-gigabyte multi-frame should not be
/// pulled into memory to show its header.
const FULL_READ_MAX: u64 = 64 * 1024 * 1024;

/// Characters of a value shown; the rest is cut and said to be.
const VALUE_MAX: usize = 512;

/// Rows returned at most. A big RT Structure Set has tens of thousands of
/// contours; the table stays usable, and the cut is reported.
const ROWS_MAX: usize = 20_000;

const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);

#[derive(Debug, Serialize, PartialEq)]
pub(super) struct Row {
    /// Nesting: 0 at the top, +1 for a sequence item, +2 for its elements.
    depth: u16,
    tag: String,
    name: String,
    vr: String,
    vm: String,
    value: String,
}

#[derive(Debug, Serialize)]
pub(super) struct Dump {
    transfer_syntax: String,
    /// The File Meta group, when the stored file has one.
    meta: Vec<Row>,
    rows: Vec<Row>,
    /// Why the listing is incomplete, when it is.
    notes: Vec<String>,
}

/// `GET /api/instances/{sop}/dump`
pub(super) async fn get_dump(State(state): State<BrowserState>, UrlPath(sop): UrlPath<String>) -> Response {
    let Some(store) = state.gateway.archive_store.get().cloned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "the archive is not open yet").into_response();
    };
    let result = tokio::task::spawn_blocking(move || dump(&store, sop.trim())).await;
    match result {
        Ok(Ok(Some(dump))) => Json(dump).into_response(),
        Ok(Ok(None)) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "the instance is no longer in the archive" })),
        )
            .into_response(),
        Ok(Err(e)) => {
            warn!(error = %format!("{e:#}"), "Archive browser: instance dump failed");
            (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": format!("{e:#}") })))
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({ "error": e.to_string() })))
            .into_response(),
    }
}

fn dump(store: &ArchiveStore, sop: &str) -> Result<Option<Dump>> {
    let Some(stored) = store.get_instance(sop)?.into_iter().next() else {
        return Ok(None);
    };
    let path = stored.file_path.as_path();
    let size = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .len();

    let mut notes = Vec::new();
    let mut out = Dump { transfer_syntax: stored.transfer_syntax.clone(), meta: Vec::new(), rows: Vec::new(), notes: Vec::new() };

    let dataset = if is_part10(path)? {
        let mut options = OpenFileOptions::new();
        if size > FULL_READ_MAX {
            options = options.read_until(PIXEL_DATA);
            notes.push(format!(
                "The file is {} MB: it was read up to the pixel data, which is not listed.",
                size / (1024 * 1024)
            ));
        }
        let file = options
            .open_file(path)
            .with_context(|| format!("cannot parse {}", path.display()))?;
        let meta = file.meta();
        out.transfer_syntax = meta.transfer_syntax().to_string();
        for element in meta.to_element_iter() {
            if let Some(value) = element.value().primitive() {
                out.meta.push(primitive_row(0, element.tag(), element.vr(), value));
            }
        }
        file.into_inner()
    } else {
        if size > FULL_READ_MAX {
            bail!("the stored dataset is {} MB, too big to list", size / (1024 * 1024));
        }
        let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        crate::dimse::scp::pdu::decode_dataset(&bytes, stored.transfer_syntax.trim())
            .with_context(|| format!("cannot parse {}", path.display()))?
    };

    let mut rows = Vec::new();
    let complete = collect(&dataset, 0, &mut rows);
    if !complete {
        notes.push(format!("Only the first {ROWS_MAX} rows are listed."));
    }
    out.rows = rows;
    out.notes = notes;
    Ok(Some(out))
}

fn is_part10(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 132];
    let mut file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let n = file.read(&mut head)?;
    Ok(n == 132 && &head[128..132] == b"DICM")
}

/// Append a row per element of `obj`, items and their elements nested below
/// their sequence. `false` once [`ROWS_MAX`] is reached.
fn collect(obj: &InMemDicomObject, depth: u16, rows: &mut Vec<Row>) -> bool {
    for element in obj {
        if rows.len() >= ROWS_MAX {
            return false;
        }
        let tag = element.tag();
        let vr = element.vr();
        match element.value() {
            Value::Primitive(value) => rows.push(primitive_row(depth, tag, vr, value)),
            Value::Sequence(seq) => {
                let items = seq.items();
                rows.push(Row {
                    depth,
                    tag: tag_text(tag),
                    name: name(tag),
                    vr: vr.to_string().to_string(),
                    vm: items.len().to_string(),
                    value: plural(items.len(), "item"),
                });
                for (i, item) in items.iter().enumerate() {
                    if rows.len() >= ROWS_MAX {
                        return false;
                    }
                    rows.push(Row {
                        depth: depth + 1,
                        tag: "(FFFE,E000)".into(),
                        name: format!("Item #{}", i + 1),
                        vr: String::new(),
                        vm: String::new(),
                        value: plural(item.iter().count(), "element"),
                    });
                    if !collect(item, depth + 2, rows) {
                        return false;
                    }
                }
            }
            Value::PixelSequence(seq) => {
                let fragments = seq.fragments();
                let bytes: usize = fragments.iter().map(Vec::len).sum();
                rows.push(Row {
                    depth,
                    tag: tag_text(tag),
                    name: name(tag),
                    vr: vr.to_string().to_string(),
                    vm: "1".into(),
                    value: format!("encapsulated: {}, {}", plural(fragments.len(), "fragment"), bytes_text(bytes)),
                });
            }
        }
    }
    true
}

fn primitive_row(depth: u16, tag: Tag, vr: VR, value: &PrimitiveValue) -> Row {
    let binary = matches!(vr, VR::OB | VR::OW | VR::OF | VR::OD | VR::OL | VR::OV | VR::UN);
    let text = if binary {
        let bytes = value.to_bytes();
        let head: Vec<String> = bytes.iter().take(16).map(|b| format!("{b:02x}")).collect();
        let more = if bytes.len() > 16 { " …" } else { "" };
        if bytes.is_empty() {
            String::new()
        } else {
            format!("{} — {}{more}", bytes_text(bytes.len()), head.join(" "))
        }
    } else {
        clip(value.to_str().trim_end_matches(['\0', ' ']))
    };
    Row {
        depth,
        tag: tag_text(tag),
        name: name(tag),
        vr: vr.to_string().to_string(),
        // A byte or word stream is one value; dicom-rs counts its bytes.
        vm: if binary { "1".to_string() } else { value.multiplicity().to_string() },
        value: text,
    }
}

fn tag_text(tag: Tag) -> String {
    format!("({:04X},{:04X})", tag.group(), tag.element())
}

/// Dictionary keyword; group lengths and private tags by what they are.
fn name(tag: Tag) -> String {
    if let Some(entry) = StandardDataDictionary.by_tag(tag) {
        return entry.alias().to_string();
    }
    if tag.element() == 0 {
        return "GroupLength".into();
    }
    if tag.group() % 2 == 1 {
        return if (0x0010..=0x00FF).contains(&tag.element()) {
            "PrivateCreator".into()
        } else {
            "Private".into()
        };
    }
    String::new()
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(VALUE_MAX) {
        Some((cut, _)) => format!("{} … ({} characters)", &text[..cut], text.chars().count()),
        None => text.to_string(),
    }
}

fn bytes_text(n: usize) -> String {
    match n {
        n if n >= 1024 * 1024 => format!("{:.1} MB", n as f64 / (1024.0 * 1024.0)),
        n if n >= 1024 => format!("{:.1} KB", n as f64 / 1024.0),
        n => plural(n, "byte"),
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dicom_core::{smallvec::smallvec, DataElement};
    use dicom_object::InMemDicomObject;

    #[test]
    fn rows_carry_name_vr_vm_and_nest_sequences() {
        let item = InMemDicomObject::from_element_iter([DataElement::new(
            Tag(0x0008, 0x1150),
            VR::UI,
            PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2"),
        )]);
        let obj = InMemDicomObject::from_element_iter([
            DataElement::new(Tag(0x0010, 0x0010), VR::PN, PrimitiveValue::from("DOE^JANE")),
            DataElement::new(
                Tag(0x0028, 0x0030),
                VR::DS,
                PrimitiveValue::Strs(smallvec!["0.5".into(), "0.5".into()]),
            ),
            DataElement::new(
                Tag(0x0008, 0x1140),
                VR::SQ,
                Value::from(dicom_core::value::DataSetSequence::from(vec![item])),
            ),
            DataElement::new(Tag(0x0029, 0x0010), VR::LO, PrimitiveValue::from("ACME")),
        ]);

        let mut rows = Vec::new();
        assert!(collect(&obj, 0, &mut rows));

        let find = |tag: &str| rows.iter().find(|r| r.tag == tag).unwrap();
        assert_eq!(find("(0010,0010)").name, "PatientName");
        assert_eq!(find("(0010,0010)").value, "DOE^JANE");
        assert_eq!(find("(0028,0030)").vm, "2");
        assert_eq!(find("(0028,0030)").value, "0.5\\0.5");
        assert_eq!(find("(0008,1140)").value, "1 item");
        assert_eq!(find("(FFFE,E000)").depth, 1);
        assert_eq!(find("(0008,1150)").depth, 2);
        assert_eq!(find("(0029,0010)").name, "PrivateCreator");
    }

    #[test]
    fn long_and_binary_values_are_summarised() {
        let long = "x".repeat(VALUE_MAX + 10);
        assert!(clip(&long).ends_with(&format!("({} characters)", VALUE_MAX + 10)));

        let row = primitive_row(0, PIXEL_DATA, VR::OB, &PrimitiveValue::U8((0..40u8).collect()));
        assert_eq!(row.value, "40 bytes — 00 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f …");
        assert_eq!(row.vm, "1");
    }
}
