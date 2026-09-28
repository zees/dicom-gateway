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
//! Datasets to and from DICOM JSON (PS3.18 Annex F), with bulk data.
//!
//! JSON exists only at the DICOMweb frontend (plan 28, Decision 1): WADO-RS
//! `/metadata` is built from Part-10 files, and a JSON STOW-RS is converted to
//! Part-10 before it is stored.
//!
//! `dicom-json` does the primitive values. The walk is our own, because
//! `dicom-json` neither writes `BulkDataURI` nor handles encapsulated pixel
//! data, writes DS and IS as strings, and drops the ideographic and phonetic
//! groups of a person name.

use std::collections::HashSet;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use bytes::Bytes;
use dicom_core::{
    header::Header,
    value::PixelFragmentSequence,
    DataElement, DicomValue, PrimitiveValue, Tag, VR,
};
use dicom_object::{mem::InMemElement, InMemDicomObject};
use serde_json::{Map, Value};

/// Binary values longer than this are sent as a `BulkDataURI`, shorter ones
/// inline.
pub const BULK_THRESHOLD: u64 = 1024;

pub const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);
pub const FLOAT_PIXEL_DATA: Tag = Tag(0x7FE0, 0x0008);
pub const DOUBLE_FLOAT_PIXEL_DATA: Tag = Tag(0x7FE0, 0x0009);
pub const SPECIFIC_CHARACTER_SET: Tag = Tag(0x0008, 0x0005);

/// Whether `tag` holds pixel data, which is bulk data whatever its size.
pub fn is_pixel_tag(tag: Tag) -> bool {
    tag == PIXEL_DATA || tag == FLOAT_PIXEL_DATA || tag == DOUBLE_FLOAT_PIXEL_DATA
}

/// Whether values of `vr` are binary, and so bulk data when long.
pub fn is_binary_vr(vr: VR) -> bool {
    matches!(vr, VR::OB | VR::OD | VR::OF | VR::OL | VR::OV | VR::OW | VR::UN)
}

/// Whether an element of this tag, VR and value length is sent as bulk data.
pub fn is_bulk(tag: Tag, vr: VR, len: u64) -> bool {
    is_pixel_tag(tag) || (is_binary_vr(vr) && len > BULK_THRESHOLD)
}

// ── Tag paths ────────────────────────────────────────────────────────────────

/// Where an element sits in a dataset: `7FE00010` at top level,
/// `00540016/0/00181072` inside the first item of a sequence (tag / item
/// index / tag). The last segment of a bulkdata URI.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TagPath(String);

impl TagPath {
    pub fn top(tag: Tag) -> Self {
        TagPath(tag_hex(tag))
    }

    /// The element `tag` in item `item` of the sequence at `self`.
    pub fn child(&self, item: usize, tag: Tag) -> Self {
        TagPath(format!("{}/{item}/{}", self.0, tag_hex(tag)))
    }

    /// Parse and normalise a path from a URL; `None` unless it is tags and
    /// item indexes in turn, starting and ending with a tag.
    pub fn parse(s: &str) -> Option<Self> {
        let steps = parse_steps(s)?;
        let mut out = TagPath::top(steps.0);
        for (item, tag) in steps.1 {
            out = out.child(item, tag);
        }
        Some(out)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The tag of a top-level element, `None` for a nested one.
    pub fn top_level_tag(&self) -> Option<Tag> {
        let (tag, rest) = parse_steps(&self.0)?;
        rest.is_empty().then_some(tag)
    }

    /// The first tag and the (item, tag) steps after it.
    pub fn steps(&self) -> (Tag, Vec<(usize, Tag)>) {
        parse_steps(&self.0).expect("a TagPath is always valid")
    }
}

impl std::fmt::Display for TagPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn tag_hex(tag: Tag) -> String {
    format!("{:04X}{:04X}", tag.0, tag.1)
}

fn parse_tag(s: &str) -> Option<Tag> {
    if s.len() != 8 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(Tag(u16::from_str_radix(&s[..4], 16).ok()?, u16::from_str_radix(&s[4..], 16).ok()?))
}

fn parse_steps(s: &str) -> Option<(Tag, Vec<(usize, Tag)>)> {
    let mut parts = s.split('/');
    let first = parse_tag(parts.next()?)?;
    let mut steps = Vec::new();
    while let Some(item) = parts.next() {
        if item.is_empty() || !item.bytes().all(|b| b.is_ascii_digit()) || item.len() > 6 {
            return None;
        }
        let tag = parse_tag(parts.next()?)?;
        steps.push((item.parse().ok()?, tag));
    }
    Some((first, steps))
}

// ── Bulk data URIs ───────────────────────────────────────────────────────────

/// Builds the absolute `BulkDataURI`s of a response.
#[derive(Clone, Debug)]
pub struct BulkUris {
    /// Scheme, authority and mount path, without a trailing slash.
    base: String,
}

impl BulkUris {
    pub fn new(base: impl Into<String>) -> Self {
        Self { base: base.into().trim_end_matches('/').to_string() }
    }

    /// Scheme, authority and mount path of the DICOMweb service.
    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn instance(&self, study_uid: &str, series_uid: &str, sop_uid: &str) -> InstanceBulk {
        InstanceBulk {
            prefix: format!(
                "{}/studies/{study_uid}/series/{series_uid}/instances/{sop_uid}/bulkdata/",
                self.base
            ),
        }
    }
}

/// The `BulkDataURI`s of one instance.
pub struct InstanceBulk {
    prefix: String,
}

impl InstanceBulk {
    pub fn uri(&self, path: &TagPath) -> String {
        format!("{}{}", self.prefix, path)
    }
}

// ── Serialize ────────────────────────────────────────────────────────────────

/// The paths of the elements a dataset sends as bulk data. Their values in
/// the dataset are ignored (a metadata read leaves them empty).
pub type BulkSet = HashSet<TagPath>;

/// The bulk elements of a fully read dataset, by [`is_bulk`].
pub fn bulk_set_of(obj: &InMemDicomObject) -> BulkSet {
    let mut set = BulkSet::new();
    collect_bulk(obj, None, &mut set);
    set
}

fn collect_bulk(obj: &InMemDicomObject, parent: Option<(&TagPath, usize)>, set: &mut BulkSet) {
    for elem in obj {
        let path = element_path(parent, elem.tag());
        match elem.value() {
            DicomValue::Sequence(seq) => {
                for (i, item) in seq.items().iter().enumerate() {
                    collect_bulk(item, Some((&path, i)), set);
                }
            }
            DicomValue::PixelSequence(_) => {
                set.insert(path);
            }
            DicomValue::Primitive(v) => {
                if is_bulk(elem.tag(), elem.vr(), v.calculate_byte_len() as u64) {
                    set.insert(path);
                }
            }
        }
    }
}

fn element_path(parent: Option<(&TagPath, usize)>, tag: Tag) -> TagPath {
    match parent {
        None => TagPath::top(tag),
        Some((path, item)) => path.child(item, tag),
    }
}

/// A dataset as a DICOM JSON object, the elements in `bulk` as `BulkDataURI`s.
pub fn to_json(obj: &InMemDicomObject, bulk: &BulkSet, uris: &InstanceBulk) -> Value {
    object_to_json(obj, None, bulk, uris)
}

fn object_to_json(
    obj: &InMemDicomObject,
    parent: Option<(&TagPath, usize)>,
    bulk: &BulkSet,
    uris: &InstanceBulk,
) -> Value {
    let mut map = Map::new();
    for elem in obj {
        let tag = elem.tag();
        // Group lengths are not part of the JSON model.
        if tag.1 == 0x0000 {
            continue;
        }
        let path = element_path(parent, tag);
        // Every string in DICOM JSON is UTF-8, whatever the stored character
        // set was; a client writing the dataset back to binary must say so.
        if tag == SPECIFIC_CHARACTER_SET {
            map.insert(tag_hex(tag), serde_json::json!({"vr": "CS", "Value": ["ISO_IR 192"]}));
            continue;
        }
        map.insert(tag_hex(tag), element_to_json(elem, &path, bulk, uris));
    }
    Value::Object(map)
}

fn element_to_json(elem: &InMemElement, path: &TagPath, bulk: &BulkSet, uris: &InstanceBulk) -> Value {
    let vr = elem.vr();
    let mut out = Map::new();
    out.insert("vr".into(), Value::String(vr.to_string().to_string()));
    let is_pixel_sequence = matches!(elem.value(), DicomValue::PixelSequence(_));
    if bulk.contains(path) || is_pixel_sequence {
        out.insert("BulkDataURI".into(), Value::String(uris.uri(path)));
        return Value::Object(out);
    }
    match elem.value() {
        DicomValue::Sequence(seq) => {
            if !seq.items().is_empty() {
                let items = seq
                    .items()
                    .iter()
                    .enumerate()
                    .map(|(i, item)| object_to_json(item, Some((path, i)), bulk, uris))
                    .collect();
                out.insert("Value".into(), Value::Array(items));
            }
        }
        DicomValue::PixelSequence(_) => unreachable!("handled as bulk data above"),
        DicomValue::Primitive(PrimitiveValue::Empty) => {}
        DicomValue::Primitive(v) => {
            if let Some(value) = primitive_to_json(vr, v, elem) {
                out.extend(value);
            }
        }
    }
    Value::Object(out)
}

/// The `Value` or `InlineBinary` entry of a primitive element; `None` when it
/// has no value.
fn primitive_to_json(vr: VR, v: &PrimitiveValue, elem: &InMemElement) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    // A value built in memory may still hold its backslash-separated form.
    let strings = || -> Vec<String> {
        v.to_multi_str().iter().flat_map(|s| s.split('\\')).map(str::to_string).collect()
    };
    let values: Vec<Value> = match vr {
        VR::AE | VR::AS | VR::CS | VR::DA | VR::DT | VR::LO | VR::SH | VR::TM | VR::UC | VR::UI => {
            strings().iter().map(|s| text_value(trim_padding(s))).collect()
        }
        // Leading spaces are significant in the long texts, and they are
        // never split on backslashes.
        VR::LT | VR::ST | VR::UT | VR::UR => {
            vec![text_value(v.to_str().trim_end_matches([' ', '\0']))]
        }
        VR::PN => strings().iter().map(|s| person_name(trim_padding(s))).collect(),
        VR::AT => match v {
            PrimitiveValue::Tags(tags) => tags.iter().map(|t| Value::String(tag_hex(*t))).collect(),
            other => other
                .to_multi_str()
                .iter()
                .map(|s| Value::String(s.chars().filter(char::is_ascii_hexdigit).collect()))
                .collect(),
        },
        VR::IS | VR::DS => strings().iter().map(|s| decimal_value(trim_padding(s))).collect(),
        VR::SQ => return None,
        // Numbers and inline binary: as dicom-json writes them.
        _ => {
            let Ok(Value::Object(map)) = dicom_json::to_value(elem) else { return None };
            return Some(map.into_iter().filter(|(k, _)| k != "vr").collect());
        }
    };
    if values.is_empty() {
        return None;
    }
    out.insert("Value".into(), Value::Array(values));
    Some(out)
}

fn trim_padding(s: &str) -> &str {
    s.trim_matches([' ', '\0'])
}

/// An empty component is `null` in DICOM JSON.
fn text_value(s: &str) -> Value {
    if s.is_empty() { Value::Null } else { Value::String(s.to_string()) }
}

/// DS and IS are JSON numbers. A value that does not parse stays a string
/// rather than being lost. Integers stay integers, so `"1"` is `1`, not `1.0`;
/// other values lose their formatting (`"1.50"` is `1.5`) — the documented cost
/// of a JSON view (plan 28, accepted limitation).
fn decimal_value(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null;
    }
    // "-0" keeps its sign, which an integer would lose.
    if let Ok(i) = s.trim_start_matches('+').parse::<i64>()
        && !(i == 0 && s.starts_with('-'))
    {
        return Value::from(i);
    }
    match s.parse::<f64>() {
        Ok(f) if f.is_finite() => serde_json::Number::from_f64(f).map_or_else(|| Value::String(s.into()), Value::Number),
        _ => Value::String(s.to_string()),
    }
}

/// A person name with its alphabetic, ideographic and phonetic groups.
fn person_name(s: &str) -> Value {
    if s.is_empty() {
        return Value::Null;
    }
    let mut map = Map::new();
    for (group, key) in s.split('=').zip(["Alphabetic", "Ideographic", "Phonetic"]) {
        let group = group.trim_end_matches([' ', '^']);
        if !group.is_empty() {
            map.insert(key.into(), Value::String(group.to_string()));
        }
    }
    Value::Object(map)
}

// ── Deserialize ──────────────────────────────────────────────────────────────

/// An element given by `BulkDataURI` in a JSON dataset.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkRef {
    pub path: TagPath,
    pub vr: VR,
    pub uri: String,
}

/// The bytes a `BulkDataURI` resolved to, as received in a STOW-RS part.
#[derive(Debug, Clone)]
pub struct BulkPart {
    /// One entry per part with this `Content-Location`; several only for the
    /// frames of compressed pixel data.
    pub parts: Vec<Bytes>,
    /// The part's media type, without parameters (`application/octet-stream`,
    /// `image/jpeg`, …).
    pub media_type: String,
    /// The `transfer-syntax` parameter of the part, if it had one.
    pub transfer_syntax: Option<String>,
}

impl BulkPart {
    /// Uncompressed data. Octet-stream is, unless its `transfer-syntax` names
    /// a compressed syntax — how a server answering `transfer-syntax=*`
    /// labels frames it sends as stored.
    pub fn is_native(&self) -> bool {
        is_native_media(&self.media_type)
            && self
                .transfer_syntax
                .as_deref()
                .filter(|ts| *ts != "*")
                .is_none_or(|ts| crate::dicomweb::part10_read::media_type_for_syntax(ts).1)
    }
}

/// Every `BulkDataURI` of a JSON dataset, at any depth.
pub fn bulk_refs(value: &Value) -> Vec<BulkRef> {
    let mut out = Vec::new();
    if let Value::Object(map) = value {
        collect_refs(map, None, &mut out);
    }
    out
}

fn collect_refs(map: &Map<String, Value>, parent: Option<(&TagPath, usize)>, out: &mut Vec<BulkRef>) {
    for (key, elem) in map {
        let Some(tag) = parse_tag(key) else { continue };
        let path = element_path(parent, tag);
        let Some(elem) = elem.as_object() else { continue };
        if let Some(Value::String(uri)) = elem.get("BulkDataURI") {
            let vr = elem
                .get("vr")
                .and_then(Value::as_str)
                .and_then(|vr| vr.parse().ok())
                .unwrap_or(VR::UN);
            out.push(BulkRef { path, vr, uri: uri.clone() });
        } else if let Some(Value::Array(items)) = elem.get("Value")
            && elem.get("vr").and_then(Value::as_str) == Some("SQ")
        {
            for (i, item) in items.iter().enumerate() {
                if let Value::Object(item) = item {
                    collect_refs(item, Some((&path, i)), out);
                }
            }
        }
    }
}

/// A dataset received as JSON, with the transfer syntax its bulk data implies.
pub struct FromJson {
    pub dataset: InMemDicomObject,
    pub transfer_syntax: String,
}

pub const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

impl FromJson {
    /// The dataset encoded as the backends take it.
    pub fn into_instance(self) -> Result<crate::backend::InstanceData> {
        use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
        let uid = |tag| {
            self.dataset
                .element(tag)
                .ok()
                .and_then(|e| e.to_str().ok())
                .map(|s| s.trim_end_matches(['\0', ' ']).to_string())
                .filter(|s| !s.is_empty())
        };
        let sop_class_uid = uid(Tag(0x0008, 0x0016)).ok_or_else(|| anyhow!("no SOP Class UID"))?;
        let sop_instance_uid = uid(Tag(0x0008, 0x0018)).ok_or_else(|| anyhow!("no SOP Instance UID"))?;
        let ts = TransferSyntaxRegistry
            .get(&self.transfer_syntax)
            .ok_or_else(|| anyhow!("unknown transfer syntax {}", self.transfer_syntax))?;
        let mut bytes = Vec::new();
        self.dataset
            .write_dataset_with_ts(&mut bytes, ts)
            .map_err(|e| anyhow!("cannot encode the dataset: {e}"))?;
        Ok(crate::backend::InstanceData {
            sop_class_uid,
            sop_instance_uid,
            transfer_syntax: self.transfer_syntax,
            payload: bytes.into(),
        })
    }
}

/// Build a dataset from one DICOM JSON object.
///
/// `resolve` answers each `BulkDataURI` with its bytes; an unresolved URI
/// fails the instance. Native bulk data gives Explicit VR Little Endian;
/// compressed pixel data gives its own transfer syntax, encapsulated with an
/// empty Basic Offset Table and one fragment per frame. The character set is
/// set to UTF-8, since every string arrived as UTF-8.
pub fn from_json(mut value: Value, mut resolve: impl FnMut(&str) -> Option<BulkPart>) -> Result<FromJson> {
    let refs = bulk_refs(&value);
    let mut transfer_syntax = EXPLICIT_VR_LE.to_string();
    let mut top_level: Vec<(Tag, VR, BulkPart)> = Vec::new();

    for r in &refs {
        let part = resolve(&r.uri).ok_or_else(|| anyhow!("bulk data {} ({}) was not in the request", r.uri, r.path))?;
        let (tag, steps) = r.path.steps();
        if steps.is_empty() {
            // Taken out of the JSON and put back as an element below: pixel
            // data can be large, and base64 would inflate it by a third.
            if let Value::Object(map) = &mut value {
                map.remove(&tag_hex(tag));
            }
            top_level.push((tag, r.vr, part));
        } else {
            // Nested bulk data is small; it goes back in as InlineBinary.
            if part.parts.len() != 1 || !part.is_native() {
                bail!("bulk data {} inside a sequence must be one native part", r.path);
            }
            let elem = nested_element_mut(&mut value, tag, &steps)
                .ok_or_else(|| anyhow!("bulk data path {} not found", r.path))?;
            elem.remove("BulkDataURI");
            elem.insert(
                "InlineBinary".into(),
                Value::String(base64::engine::general_purpose::STANDARD.encode(&part.parts[0])),
            );
        }
    }

    empty_sequences(&mut value);
    let mut dataset: InMemDicomObject =
        dicom_json::from_value(value).context("not a valid DICOM JSON dataset")?;

    for (tag, vr, part) in top_level {
        if part.is_native() {
            let bytes = concat_parts(&part.parts);
            if tag == PIXEL_DATA {
                check_native_length(&dataset, bytes.len())?;
            }
            let vr = if vr == VR::UN && tag == PIXEL_DATA { VR::OW } else { vr };
            dataset.put(DataElement::new(tag, vr, PrimitiveValue::from(bytes)));
        } else {
            if tag != PIXEL_DATA {
                bail!("only pixel data can be compressed, not {}", TagPath::top(tag));
            }
            let ts = part
                .transfer_syntax
                .clone()
                .filter(|ts| ts != "*")
                .or_else(|| default_syntax_for_media(&part.media_type).map(str::to_string))
                .ok_or_else(|| anyhow!("no transfer syntax for pixel data of type {}", part.media_type))?;
            let frames = number_of_frames(&dataset);
            if part.parts.len() as u32 != frames {
                bail!(
                    "compressed pixel data has {} part(s) for {frames} frame(s); one part per frame is required",
                    part.parts.len()
                );
            }
            let fragments: Vec<Vec<u8>> = part
                .parts
                .iter()
                .map(|p| {
                    let mut f = p.to_vec();
                    if f.len() % 2 == 1 {
                        f.push(0);
                    }
                    f
                })
                .collect();
            dataset.put(DataElement::new(
                PIXEL_DATA,
                VR::OB,
                DicomValue::PixelSequence(PixelFragmentSequence::new_fragments(fragments)),
            ));
            transfer_syntax = ts;
        }
    }

    dataset.put(DataElement::new(SPECIFIC_CHARACTER_SET, VR::CS, PrimitiveValue::from("ISO_IR 192")));
    Ok(FromJson { dataset, transfer_syntax })
}

/// Give every SQ element without a `Value` an empty one. That is how an
/// empty sequence is written (by dcmtk and by [`to_json`]), and `dicom-json`
/// would otherwise read it as an empty primitive, which is not written back.
fn empty_sequences(value: &mut Value) {
    let Value::Object(map) = value else { return };
    for elem in map.values_mut() {
        let Value::Object(elem) = elem else { continue };
        if elem.get("vr").and_then(Value::as_str) != Some("SQ") {
            continue;
        }
        match elem.get_mut("Value") {
            Some(Value::Array(items)) => items.iter_mut().for_each(empty_sequences),
            _ => {
                elem.insert("Value".into(), Value::Array(Vec::new()));
            }
        }
    }
}

/// NumberOfFrames of a JSON dataset, 1 when absent.
pub fn number_of_frames_json(value: &Value) -> usize {
    let v = &value["00280008"]["Value"][0];
    v.as_u64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).map_or(1, |n| n.max(1) as usize)
}

/// A UID of a JSON dataset by its `GGGGEEEE` key, empty when absent.
pub fn uid_in_json(value: &Value, key: &str) -> String {
    value[key]["Value"][0].as_str().unwrap_or_default().to_string()
}

fn nested_element_mut<'a>(value: &'a mut Value, tag: Tag, steps: &[(usize, Tag)]) -> Option<&'a mut Map<String, Value>> {
    let mut elem = value.as_object_mut()?.get_mut(&tag_hex(tag))?.as_object_mut()?;
    for (item, tag) in steps {
        elem = elem
            .get_mut("Value")?
            .as_array_mut()?
            .get_mut(*item)?
            .as_object_mut()?
            .get_mut(&tag_hex(*tag))?
            .as_object_mut()?;
    }
    Some(elem)
}

fn concat_parts(parts: &[Bytes]) -> Vec<u8> {
    let mut out = Vec::with_capacity(parts.iter().map(Bytes::len).sum());
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

fn is_native_media(media_type: &str) -> bool {
    media_type.eq_ignore_ascii_case("application/octet-stream")
}

/// The transfer syntax a compressed media type stands for when the part does
/// not say (PS3.18 table 8.7.3-5, the default of each type).
pub fn default_syntax_for_media(media_type: &str) -> Option<&'static str> {
    match media_type.to_ascii_lowercase().as_str() {
        "image/jpeg" => Some("1.2.840.10008.1.2.4.50"),
        "image/jls" => Some("1.2.840.10008.1.2.4.80"),
        "image/jp2" => Some("1.2.840.10008.1.2.4.90"),
        "image/jphc" => Some("1.2.840.10008.1.2.4.201"),
        "image/dicom-rle" => Some("1.2.840.10008.1.2.5"),
        _ => None,
    }
}

fn uint(obj: &InMemDicomObject, tag: Tag) -> Option<u64> {
    let elem = obj.element(tag).ok()?;
    elem.to_int::<i64>().ok().and_then(|v| u64::try_from(v).ok())
        .or_else(|| elem.to_str().ok()?.trim().parse().ok())
}

/// NumberOfFrames, 1 when absent.
pub fn number_of_frames(obj: &InMemDicomObject) -> u32 {
    uint(obj, Tag(0x0028, 0x0008)).map_or(1, |n| n.max(1) as u32)
}

/// Bytes of one native frame: Rows × Columns × SamplesPerPixel ×
/// BitsAllocated / 8. `None` without the image attributes, or for bit-packed
/// frames that do not end on a byte.
pub fn native_frame_len(obj: &InMemDicomObject) -> Option<u64> {
    let rows = uint(obj, Tag(0x0028, 0x0010))?;
    let cols = uint(obj, Tag(0x0028, 0x0011))?;
    let spp = uint(obj, Tag(0x0028, 0x0002)).unwrap_or(1);
    let bits = uint(obj, Tag(0x0028, 0x0100))?;
    let total_bits = rows * cols * spp * bits;
    total_bits.is_multiple_of(8).then_some(total_bits / 8)
}

fn check_native_length(obj: &InMemDicomObject, len: usize) -> Result<()> {
    let Some(frame) = native_frame_len(obj) else { return Ok(()) };
    let expected = frame * u64::from(number_of_frames(obj));
    let len = len as u64;
    // A value is padded to even length.
    if len == expected || (expected % 2 == 1 && len == expected + 1) {
        Ok(())
    } else {
        bail!("native pixel data is {len} bytes, but Rows × Columns × … gives {expected}")
    }
}

/// A new SQ element holding `items`.
#[cfg(test)]
pub(crate) fn sequence(tag: Tag, items: Vec<InMemDicomObject>) -> InMemElement {
    use dicom_core::{value::DataSetSequence, Length};
    DataElement::new(tag, VR::SQ, DataSetSequence::new(items, Length::UNDEFINED))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uris() -> InstanceBulk {
        BulkUris::new("http://gw/dicomweb/").instance("1", "2", "3")
    }

    fn put_str(obj: &mut InMemDicomObject, tag: Tag, vr: VR, s: &str) {
        obj.put(DataElement::new(tag, vr, PrimitiveValue::from(s)));
    }

    fn native_part(bytes: Vec<u8>) -> BulkPart {
        BulkPart { parts: vec![Bytes::from(bytes)], media_type: "application/octet-stream".into(), transfer_syntax: None }
    }

    #[test]
    fn tag_paths_parse_and_normalise() {
        assert_eq!(TagPath::parse("7fe00010").unwrap().as_str(), "7FE00010");
        let nested = TagPath::parse("00540016/0/00181072").unwrap();
        assert_eq!(nested, TagPath::top(Tag(0x0054, 0x0016)).child(0, Tag(0x0018, 0x1072)));
        assert_eq!(nested.top_level_tag(), None);
        for bad in ["", "7FE0001", "7FE00010/", "7FE00010/x/00100010", "7FE00010/0", "../etc", "7FE00010//00100010"] {
            assert!(TagPath::parse(bad).is_none(), "{bad:?} must not parse");
        }
    }

    #[test]
    fn values_are_written_as_dicom_json() {
        let mut obj = InMemDicomObject::new_empty();
        put_str(&mut obj, SPECIFIC_CHARACTER_SET, VR::CS, "ISO_IR 100");
        put_str(&mut obj, Tag(0x0010, 0x0010), VR::PN, "Doe^John=山田^太郎");
        put_str(&mut obj, Tag(0x0008, 0x0060), VR::CS, "CT ");
        put_str(&mut obj, Tag(0x0020, 0x0013), VR::IS, "7 ");
        put_str(&mut obj, Tag(0x0018, 0x0050), VR::DS, "1.50\\2\\junk");
        put_str(&mut obj, Tag(0x0008, 0x0018), VR::UI, "1.2.3\0");
        obj.put(DataElement::new(Tag(0x0028, 0x0010), VR::US, PrimitiveValue::from(512u16)));
        obj.put(DataElement::new(Tag(0x0020, 0x9165), VR::AT, PrimitiveValue::Tags(vec![Tag(0x0010, 0x0020)].into())));
        let json = to_json(&obj, &BulkSet::new(), &uris());
        assert_eq!(json["00080005"]["Value"][0], "ISO_IR 192", "the strings are UTF-8 now");
        assert_eq!(json["00100010"]["Value"][0]["Alphabetic"], "Doe^John");
        assert_eq!(json["00100010"]["Value"][0]["Ideographic"], "山田^太郎");
        assert_eq!(json["00080060"]["Value"][0], "CT");
        assert_eq!(json["00200013"]["Value"][0], 7);
        // DS normalisation: "1.50" comes back as 1.5 (accepted limitation).
        assert_eq!(json["00180050"]["Value"], serde_json::json!([1.5, 2, "junk"]));
        assert_eq!(json["00080018"]["Value"][0], "1.2.3");
        assert_eq!(json["00280010"]["Value"][0], 512);
        assert_eq!(json["00209165"]["Value"][0], "00100020");
    }

    #[test]
    fn long_binary_values_become_bulk_data_uris_at_any_depth() {
        let mut item = InMemDicomObject::new_empty();
        item.put(DataElement::new(Tag(0x0018, 0x1072), VR::OB, PrimitiveValue::from(vec![1u8; 2000])));
        item.put(DataElement::new(Tag(0x0018, 0x1073), VR::OB, PrimitiveValue::from(vec![2u8; 1024])));
        let mut obj = InMemDicomObject::new_empty();
        obj.put(sequence(Tag(0x0054, 0x0016), vec![item]));
        obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(vec![0u8; 16])));

        let bulk = bulk_set_of(&obj);
        let json = to_json(&obj, &bulk, &uris());
        let nested = &json["00540016"]["Value"][0];
        assert_eq!(
            nested["00181072"]["BulkDataURI"],
            "http://gw/dicomweb/studies/1/series/2/instances/3/bulkdata/00540016/0/00181072"
        );
        // At the threshold the value is still inline.
        assert!(nested["00181073"]["InlineBinary"].is_string());
        // Pixel data is bulk data whatever its size.
        assert_eq!(json["7FE00010"]["vr"], "OW");
        assert!(json["7FE00010"]["BulkDataURI"].as_str().unwrap().ends_with("/bulkdata/7FE00010"));
    }

    #[test]
    fn encapsulated_pixel_data_turns_into_a_bulk_data_uri() {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(
            PIXEL_DATA,
            VR::OB,
            DicomValue::PixelSequence(PixelFragmentSequence::new_fragments(vec![vec![1u8, 2]])),
        ));
        let json = to_json(&obj, &BulkSet::new(), &uris());
        assert!(json["7FE00010"]["BulkDataURI"].is_string());
    }

    fn ct_json() -> Value {
        serde_json::json!({
            "00080016": {"vr": "UI", "Value": ["1.2.840.10008.5.1.4.1.1.2"]},
            "00080018": {"vr": "UI", "Value": ["1.2.3.4"]},
            "00100010": {"vr": "PN", "Value": [{"Alphabetic": "Müller^Jürgen"}]},
            "00280002": {"vr": "US", "Value": [1]},
            "00280010": {"vr": "US", "Value": [2]},
            "00280011": {"vr": "US", "Value": [2]},
            "00280100": {"vr": "US", "Value": [16]},
            "7FE00010": {"vr": "OW", "BulkDataURI": "pixels"}
        })
    }

    #[test]
    fn native_json_round_trips_to_explicit_little_endian() {
        let parsed = from_json(ct_json(), |uri| (uri == "pixels").then(|| native_part(vec![7u8; 8]))).unwrap();
        assert_eq!(parsed.transfer_syntax, EXPLICIT_VR_LE);
        let ds = &parsed.dataset;
        assert_eq!(ds.element(PIXEL_DATA).unwrap().to_bytes().unwrap().as_ref(), &[7u8; 8]);
        assert_eq!(ds.element(SPECIFIC_CHARACTER_SET).unwrap().to_str().unwrap(), "ISO_IR 192");
        assert_eq!(ds.element(Tag(0x0010, 0x0010)).unwrap().to_str().unwrap(), "Müller^Jürgen");

        // And back: the JSON is what went in, pixel data as a URI.
        let json = to_json(ds, &bulk_set_of(ds), &uris());
        assert_eq!(json["00100010"], ct_json()["00100010"]);
        assert_eq!(json["00280010"], ct_json()["00280010"]);
    }

    #[test]
    fn native_pixel_data_of_the_wrong_length_fails() {
        let err = from_json(ct_json(), |_| Some(native_part(vec![0u8; 6]))).err().unwrap();
        assert!(err.to_string().contains("gives 8"), "{err}");
    }

    #[test]
    fn an_unresolved_uri_fails() {
        assert!(from_json(ct_json(), |_| None).is_err());
    }

    #[test]
    fn compressed_pixel_data_is_encapsulated_in_its_syntax() {
        let part = BulkPart {
            parts: vec![Bytes::from_static(b"\xFF\xD8abc")],
            media_type: "image/jls".into(),
            transfer_syntax: None,
        };
        let parsed = from_json(ct_json(), |_| Some(part.clone())).unwrap();
        assert_eq!(parsed.transfer_syntax, "1.2.840.10008.1.2.4.80");
        let DicomValue::PixelSequence(seq) = parsed.dataset.element(PIXEL_DATA).unwrap().value() else {
            panic!("not encapsulated")
        };
        assert!(seq.offset_table().is_empty());
        assert_eq!(seq.fragments().len(), 1);
        assert_eq!(seq.fragments()[0].len() % 2, 0, "fragments are padded to even length");
    }

    #[test]
    fn empty_sequences_and_negative_zero_survive_a_round_trip() {
        let json = serde_json::json!({
            "00081111": {"vr": "SQ"},
            "00540016": {"vr": "SQ", "Value": [{"00091033": {"vr": "SQ"}}]},
            "00200037": {"vr": "DS", "Value": [1, -0.0, 0]}
        });
        let parsed = from_json(json, |_| None).unwrap();
        let ds = &parsed.dataset;
        assert_eq!(ds.element(Tag(0x0008, 0x1111)).unwrap().items().map(<[_]>::len), Some(0));
        let item = &ds.element(Tag(0x0054, 0x0016)).unwrap().items().unwrap()[0];
        assert_eq!(item.element(Tag(0x0009, 0x1033)).unwrap().items().map(<[_]>::len), Some(0));
        let back = to_json(ds, &BulkSet::new(), &uris());
        assert_eq!(back["00081111"], serde_json::json!({"vr": "SQ"}));
        let orientation = &back["00200037"]["Value"];
        assert!(orientation[1].as_f64().unwrap().is_sign_negative(), "{orientation}");
        assert_eq!(decimal_value("-0"), serde_json::json!(-0.0));
    }

    #[test]
    fn floats_parse_back_to_the_same_bits() {
        let max = f64::from(f32::MAX);
        let text = serde_json::to_string(&serde_json::json!([max])).unwrap();
        let back: Vec<f64> = serde_json::from_str(&text).unwrap();
        assert_eq!(back[0].to_bits(), max.to_bits(), "{text}");
    }

    #[test]
    fn nested_bulk_data_goes_back_inline() {
        let json = serde_json::json!({
            "00540016": {"vr": "SQ", "Value": [{
                "00181072": {"vr": "OB", "BulkDataURI": "nested"}
            }]}
        });
        let refs = bulk_refs(&json);
        assert_eq!(refs[0].path.as_str(), "00540016/0/00181072");
        let parsed = from_json(json, |_| Some(native_part(vec![9u8; 2000]))).unwrap();
        let seq = parsed.dataset.element(Tag(0x0054, 0x0016)).unwrap();
        let item = &seq.items().unwrap()[0];
        assert_eq!(item.element(Tag(0x0018, 0x1072)).unwrap().to_bytes().unwrap().len(), 2000);
    }
}
