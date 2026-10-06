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
//! Rewriting top-level attributes of a stored instance in place (plan 32).
//!
//! The archive stores datasets verbatim and never re-encodes them, and a
//! rewrite keeps that: the top-level elements are walked by hand, only their
//! byte offsets are recorded, and the new file is spliced together from
//!
//! * the file's own preamble and File Meta group (UIDs and transfer syntax do
//!   not change),
//! * every untouched top-level element, byte for byte,
//! * the replaced elements, encoded here,
//! * a new item of the Original Attributes Sequence `(0400,0561)` holding the
//!   previous values (PS3.3 C.12.1),
//! * and everything after `(0400,0561)` — PixelData included — copied as one
//!   raw byte range, streamed from the old file.
//!
//! Only Little Endian datasets are handled. Deflated and Big Endian transfer
//! syntaxes are refused: a splice cannot work on their byte stream.

use anyhow::{anyhow, bail, Context, Result};
use dicom_core::Tag;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::ingest::tmp_path_for;
use super::part10::parse_part10_header;
use crate::dicomweb::part10::part10_header;

pub const TAG_SPECIFIC_CHARACTER_SET: Tag = Tag(0x0008, 0x0005);
pub const TAG_PATIENT_NAME: Tag = Tag(0x0010, 0x0010);
pub const TAG_PATIENT_ID: Tag = Tag(0x0010, 0x0020);
pub const TAG_ISSUER_OF_PATIENT_ID: Tag = Tag(0x0010, 0x0021);
pub const TAG_TYPE_OF_PATIENT_ID: Tag = Tag(0x0010, 0x0022);
pub const TAG_PATIENT_BIRTH_DATE: Tag = Tag(0x0010, 0x0030);
pub const TAG_PATIENT_SEX: Tag = Tag(0x0010, 0x0040);
pub const TAG_OTHER_PATIENT_IDS_SEQUENCE: Tag = Tag(0x0010, 0x1002);
pub const TAG_MODIFIED_ATTRIBUTES_SEQUENCE: Tag = Tag(0x0400, 0x0550);
pub const TAG_ORIGINAL_ATTRIBUTES_SEQUENCE: Tag = Tag(0x0400, 0x0561);
pub const TAG_ATTRIBUTE_MODIFICATION_DATETIME: Tag = Tag(0x0400, 0x0562);
pub const TAG_MODIFYING_SYSTEM: Tag = Tag(0x0400, 0x0563);
pub const TAG_SOURCE_OF_PREVIOUS_VALUES: Tag = Tag(0x0400, 0x0564);
pub const TAG_REASON_FOR_MODIFICATION: Tag = Tag(0x0400, 0x0565);

const ITEM: Tag = Tag(0xFFFE, 0xE000);
const ITEM_END: Tag = Tag(0xFFFE, 0xE00D);
const SEQUENCE_END: Tag = Tag(0xFFFE, 0xE0DD);
const UNDEFINED: u32 = 0xFFFF_FFFF;

/// Group length elements that a rewrite would make wrong; they are retired,
/// so they are dropped rather than recomputed.
const GROUP_LENGTHS: [Tag; 3] = [Tag(0x0008, 0x0000), Tag(0x0010, 0x0000), Tag(0x0400, 0x0000)];

/// How much of a file is read to find the elements up to `(0400,0561)`. A
/// header region larger than this falls back to reading the whole file.
const HEAD_PROBE: usize = 1 << 20;

/// The VR of every attribute a patient change can touch, for encoding a new
/// value or an empty "was absent" entry in the Modified Attributes item.
pub fn vr_of(tag: Tag) -> [u8; 2] {
    match tag {
        TAG_SPECIFIC_CHARACTER_SET | TAG_PATIENT_SEX | TAG_TYPE_OF_PATIENT_ID
        | TAG_REASON_FOR_MODIFICATION => *b"CS",
        TAG_PATIENT_NAME => *b"PN",
        TAG_PATIENT_BIRTH_DATE => *b"DA",
        TAG_ATTRIBUTE_MODIFICATION_DATETIME => *b"DT",
        TAG_OTHER_PATIENT_IDS_SEQUENCE | TAG_MODIFIED_ATTRIBUTES_SEQUENCE
        | TAG_ORIGINAL_ATTRIBUTES_SEQUENCE => *b"SQ",
        _ => *b"LO",
    }
}

// ── Scanning ─────────────────────────────────────────────────────────────────

/// One element's position in a byte buffer.
#[derive(Debug, Clone, Copy)]
pub struct Element {
    pub tag: Tag,
    pub start: usize,
    pub value_start: usize,
    pub end: usize,
    /// The value length was undefined (a sequence written with delimiters).
    pub undefined: bool,
}

impl Element {
    pub fn raw<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        &buf[self.start..self.end]
    }

    /// The value bytes; for an undefined-length sequence, the items without
    /// the sequence delimiter.
    pub fn value<'a>(&self, buf: &'a [u8]) -> &'a [u8] {
        let end = if self.undefined { self.end - 8 } else { self.end };
        &buf[self.value_start..end]
    }
}

#[derive(Debug)]
enum ScanError {
    /// An element runs past the end of the buffer: read more of the file.
    NeedMore,
    Malformed(String),
}

type Scan<T> = std::result::Result<T, ScanError>;

fn u16_at(buf: &[u8], pos: usize) -> Scan<u16> {
    buf.get(pos..pos + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(ScanError::NeedMore)
}

fn u32_at(buf: &[u8], pos: usize) -> Scan<u32> {
    buf.get(pos..pos + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(ScanError::NeedMore)
}

fn tag_at(buf: &[u8], pos: usize) -> Scan<Tag> {
    Ok(Tag(u16_at(buf, pos)?, u16_at(buf, pos + 2)?))
}

/// VRs whose explicit encoding has a 4-byte length (PS3.5 7.1.2).
fn long_length_vr(vr: &[u8]) -> bool {
    matches!(vr, b"OB" | b"OD" | b"OF" | b"OL" | b"OV" | b"OW" | b"SQ" | b"SV" | b"UC" | b"UN" | b"UR" | b"UT" | b"UV")
}

/// Parse the element starting at `pos`.
fn element_at(buf: &[u8], pos: usize, explicit: bool) -> Scan<Element> {
    let tag = tag_at(buf, pos)?;
    let (len, value_start, implicit_contents) = if explicit {
        let vr = buf.get(pos + 4..pos + 6).ok_or(ScanError::NeedMore)?;
        if !vr.iter().all(u8::is_ascii_uppercase) {
            return Err(ScanError::Malformed(format!("bad VR at offset {pos} for {tag}")));
        }
        if long_length_vr(vr) {
            // An undefined-length UN holds Implicit VR LE (PS3.5 6.2.2).
            (u32_at(buf, pos + 8)?, pos + 12, vr == b"UN")
        } else {
            (u32::from(u16_at(buf, pos + 6)?), pos + 8, false)
        }
    } else {
        (u32_at(buf, pos + 4)?, pos + 8, true)
    };
    if len == UNDEFINED {
        let end = skip_sequence(buf, value_start, explicit && !implicit_contents)?;
        return Ok(Element { tag, start: pos, value_start, end, undefined: true });
    }
    let end = value_start + len as usize;
    if end > buf.len() {
        return Err(ScanError::NeedMore);
    }
    Ok(Element { tag, start: pos, value_start, end, undefined: false })
}

/// Skip the items of an undefined-length sequence (or encapsulated pixel
/// data) starting at `pos`; returns the offset after its delimiter.
fn skip_sequence(buf: &[u8], mut pos: usize, explicit: bool) -> Scan<usize> {
    loop {
        let tag = tag_at(buf, pos)?;
        let len = u32_at(buf, pos + 4)?;
        match tag {
            SEQUENCE_END => return Ok(pos + 8),
            ITEM if len == UNDEFINED => pos = skip_item(buf, pos + 8, explicit)?,
            ITEM => {
                pos += 8 + len as usize;
                if pos > buf.len() {
                    return Err(ScanError::NeedMore);
                }
            }
            other => return Err(ScanError::Malformed(format!("expected an item, found {other} at offset {pos}"))),
        }
    }
}

/// Skip the elements of an undefined-length item; returns the offset after
/// its delimiter.
fn skip_item(buf: &[u8], mut pos: usize, explicit: bool) -> Scan<usize> {
    loop {
        if tag_at(buf, pos)? == ITEM_END {
            return Ok(pos + 8);
        }
        pos = element_at(buf, pos, explicit)?.end;
    }
}

/// The elements of a dataset (or item content) in `buf[start..end]`.
fn elements_in(buf: &[u8], start: usize, end: usize, explicit: bool) -> Result<Vec<Element>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let element = element_at(&buf[..end], pos, explicit).map_err(scan_error)?;
        pos = element.end;
        out.push(element);
    }
    Ok(out)
}

/// The content ranges of the items in a sequence value.
fn items_in(buf: &[u8], start: usize, end: usize, explicit: bool) -> Result<Vec<(usize, usize)>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let tag = tag_at(buf, pos).map_err(scan_error)?;
        let len = u32_at(buf, pos + 4).map_err(scan_error)?;
        if tag != ITEM {
            bail!("expected an item, found {tag}");
        }
        if len == UNDEFINED {
            let after = skip_item(&buf[..end], pos + 8, explicit).map_err(scan_error)?;
            out.push((pos + 8, after - 8));
            pos = after;
        } else {
            let content_end = pos + 8 + len as usize;
            if content_end > end {
                bail!("item runs past its sequence");
            }
            out.push((pos + 8, content_end));
            pos = content_end;
        }
    }
    Ok(out)
}

fn scan_error(e: ScanError) -> anyhow::Error {
    match e {
        ScanError::NeedMore => anyhow!("dataset is truncated"),
        ScanError::Malformed(m) => anyhow!("dataset is malformed: {m}"),
    }
}

// ── A stored file, opened for rewriting ──────────────────────────────────────

/// A stored instance: its leading bytes, the top-level elements found in
/// them up to `(0400,0561)`, and where the untouched remainder begins.
pub struct FileView {
    pub path: PathBuf,
    pub transfer_syntax: String,
    pub explicit: bool,
    /// Leading bytes of the file (at least up to `tail`).
    head: Vec<u8>,
    /// Offset of the dataset in the file; 0 for a legacy bare dataset.
    dataset_offset: usize,
    /// Whether the file has a Part-10 header of its own.
    part10: bool,
    /// Top-level elements up to and including `(0400,0561)`; offsets are
    /// into `head`.
    pub elements: Vec<Element>,
    /// File offset where the untouched remainder starts.
    tail: usize,
}

impl FileView {
    /// Open a stored file. `fallback_ts` is the transfer syntax recorded in
    /// the index, used for a legacy file without a Part-10 header.
    pub fn open(path: &Path, fallback_ts: &str) -> Result<Self> {
        let mut file = std::fs::File::open(path)
            .with_context(|| format!("Cannot open archive file: {}", path.display()))?;
        let size = file.metadata()?.len() as usize;
        let mut head = vec![0u8; size.min(HEAD_PROBE)];
        file.read_exact(&mut head)
            .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
        loop {
            match Self::scan(path, &head, head.len() == size, fallback_ts) {
                Ok(view) => return Ok(view),
                Err(ScanError::NeedMore) if head.len() < size => {
                    head = std::fs::read(path)
                        .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
                }
                Err(e) => return Err(scan_error(e)).with_context(|| path.display().to_string()),
            }
        }
    }

    /// `complete`: `head` is the whole file.
    fn scan(path: &Path, head: &[u8], complete: bool, fallback_ts: &str) -> Scan<Self> {
        let (transfer_syntax, dataset_offset, part10) = match parse_part10_header(head) {
            Some((ts, offset)) => (ts, offset, true),
            None if head.len() >= 132 && &head[128..132] == b"DICM" => return Err(ScanError::NeedMore),
            None => (fallback_ts.to_string(), 0, false),
        };
        let ts = transfer_syntax.trim_end_matches('\0').trim().to_string();
        let explicit = match ts.as_str() {
            "1.2.840.10008.1.2" => false,
            "1.2.840.10008.1.2.2" | "1.2.840.10008.1.2.1.99" | "1.2.840.10008.1.2.4.95" => {
                return Err(ScanError::Malformed(format!(
                    "transfer syntax {ts} cannot be rewritten in place"
                )))
            }
            _ => true,
        };
        let mut elements = Vec::new();
        let mut pos = dataset_offset;
        let tail = loop {
            if pos >= head.len() {
                if !complete {
                    return Err(ScanError::NeedMore);
                }
                break pos; // the dataset ends before (0400,0561)
            }
            let tag = tag_at(head, pos)?;
            if tag > TAG_ORIGINAL_ATTRIBUTES_SEQUENCE {
                break pos;
            }
            let element = element_at(head, pos, explicit)?;
            pos = element.end;
            elements.push(element);
        };
        Ok(Self {
            path: path.to_path_buf(),
            transfer_syntax: ts,
            explicit,
            head: head.to_vec(),
            dataset_offset,
            part10,
            elements,
            tail,
        })
    }

    pub fn element(&self, tag: Tag) -> Option<&Element> {
        self.elements.iter().find(|e| e.tag == tag)
    }

    pub fn raw(&self, tag: Tag) -> Option<&[u8]> {
        self.element(tag).map(|e| e.raw(&self.head))
    }

    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// The file's Specific Character Set.
    pub fn charset(&self) -> Charset {
        let value = self
            .element(TAG_SPECIFIC_CHARACTER_SET)
            .map(|e| String::from_utf8_lossy(e.value(&self.head)).trim_end_matches(['\0', ' ']).trim().to_string())
            .unwrap_or_default();
        Charset::from_value(&value)
    }

    /// The given top-level elements, decoded (with the file's character set),
    /// as an object.
    pub fn decode(&self, tags: &[Tag]) -> Result<dicom_object::InMemDicomObject> {
        let mut wanted: Vec<&Element> = self
            .elements
            .iter()
            .filter(|e| e.tag == TAG_SPECIFIC_CHARACTER_SET || tags.contains(&e.tag))
            .collect();
        wanted.sort_by_key(|e| e.tag);
        let bytes: Vec<u8> = wanted.iter().flat_map(|e| e.raw(&self.head).iter().copied()).collect();
        decode_dataset(&bytes, &self.transfer_syntax)
    }

    /// Items of the Original Attributes Sequence, newest last, as content
    /// ranges into [`head`](Self::head).
    pub fn original_attributes_items(&self) -> Result<Vec<(usize, usize)>> {
        match self.element(TAG_ORIGINAL_ATTRIBUTES_SEQUENCE) {
            None => Ok(Vec::new()),
            Some(e) => {
                let value = e.value(&self.head);
                let start = e.value_start;
                items_in(&self.head, start, start + value.len(), self.explicit)
            }
        }
    }

    /// The elements of an item content range.
    pub fn item_elements(&self, range: (usize, usize)) -> Result<Vec<Element>> {
        elements_in(&self.head, range.0, range.1, self.explicit)
    }

    /// Items of a top-level sequence as content ranges.
    pub fn sequence_items(&self, tag: Tag) -> Result<Vec<(usize, usize)>> {
        match self.element(tag) {
            None => Ok(Vec::new()),
            Some(e) => {
                let len = e.value(&self.head).len();
                items_in(&self.head, e.value_start, e.value_start + len, self.explicit)
            }
        }
    }

    /// Items of a sequence element found inside an item.
    pub fn nested_items(&self, element: &Element) -> Result<Vec<(usize, usize)>> {
        let len = element.value(&self.head).len();
        items_in(&self.head, element.value_start, element.value_start + len, self.explicit)
    }
}

/// Decode dataset bytes in `ts`.
pub fn decode_dataset(bytes: &[u8], ts: &str) -> Result<dicom_object::InMemDicomObject> {
    use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
    let ts_obj = TransferSyntaxRegistry
        .get(ts)
        .or_else(|| TransferSyntaxRegistry.get("1.2.840.10008.1.2.1"))
        .ok_or_else(|| anyhow!("no transfer syntax"))?;
    dicom_object::InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(bytes), ts_obj)
        .map_err(|e| anyhow!("cannot decode elements: {e}"))
}

// ── Character sets ───────────────────────────────────────────────────────────

/// The Specific Character Set, as far as writing a new value is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Charset {
    /// Absent or `ISO_IR 6`: ASCII only.
    Default,
    /// `ISO_IR 192`.
    Utf8,
    /// `ISO_IR 100`.
    Latin1,
    /// Anything else (ISO 2022 code extensions, other single-byte sets).
    Other(String),
}

impl Charset {
    fn from_value(value: &str) -> Self {
        match value {
            "" | "ISO_IR 6" => Charset::Default,
            "ISO_IR 192" => Charset::Utf8,
            "ISO_IR 100" => Charset::Latin1,
            other => Charset::Other(other.to_string()),
        }
    }
}

/// Encode `s` for a file in `charset`. `Ok(None)` means it needs a wider
/// character set than the file declares (only from `Default`, where every
/// existing value is ASCII and so already valid UTF-8).
pub fn encode_text(s: &str, charset: &Charset) -> Result<Option<Vec<u8>>> {
    if s.is_ascii() {
        return Ok(Some(s.as_bytes().to_vec()));
    }
    match charset {
        Charset::Utf8 => Ok(Some(s.as_bytes().to_vec())),
        Charset::Latin1 => s
            .chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect::<Option<Vec<u8>>>()
            .map(Some)
            .ok_or_else(|| anyhow!("\"{s}\" cannot be written in the file's character set ISO_IR 100")),
        Charset::Default => Ok(None),
        Charset::Other(cs) => bail!("\"{s}\" cannot be written in the file's character set {cs}"),
    }
}

// ── Encoding ─────────────────────────────────────────────────────────────────

fn put_tag(out: &mut Vec<u8>, tag: Tag) {
    out.extend_from_slice(&tag.0.to_le_bytes());
    out.extend_from_slice(&tag.1.to_le_bytes());
}

/// Encode one primitive element; the value is padded to even length.
pub fn encode_element(tag: Tag, vr: [u8; 2], value: &[u8], explicit: bool) -> Vec<u8> {
    let mut value = value.to_vec();
    if value.len() % 2 == 1 {
        value.push(if &vr == b"UI" || &vr == b"OB" { 0 } else { b' ' });
    }
    let mut out = Vec::with_capacity(value.len() + 12);
    put_tag(&mut out, tag);
    if explicit {
        out.extend_from_slice(&vr);
        if long_length_vr(&vr) {
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        } else {
            out.extend_from_slice(&(value.len() as u16).to_le_bytes());
        }
    } else {
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(&value);
    out
}

/// Encode a sequence with undefined lengths from item contents.
pub fn encode_sequence<'a>(tag: Tag, items: impl IntoIterator<Item = &'a [u8]>, explicit: bool) -> Vec<u8> {
    let mut out = Vec::new();
    put_tag(&mut out, tag);
    if explicit {
        out.extend_from_slice(b"SQ\0\0");
    }
    out.extend_from_slice(&UNDEFINED.to_le_bytes());
    for item in items {
        put_tag(&mut out, ITEM);
        out.extend_from_slice(&UNDEFINED.to_le_bytes());
        out.extend_from_slice(item);
        put_tag(&mut out, ITEM_END);
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    put_tag(&mut out, SEQUENCE_END);
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

/// An empty element, standing for "was absent" in a Modified Attributes item.
pub fn encode_empty(tag: Tag, explicit: bool) -> Vec<u8> {
    let vr = vr_of(tag);
    if &vr == b"SQ" {
        let mut out = Vec::new();
        put_tag(&mut out, tag);
        if explicit {
            out.extend_from_slice(b"SQ\0\0");
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        return out;
    }
    encode_element(tag, vr, &[], explicit)
}

// ── Rewriting ────────────────────────────────────────────────────────────────

/// What happens to one top-level element.
#[derive(Debug, Clone)]
pub enum Edit {
    /// Replace (or insert) it with this complete encoded element.
    Set(Vec<u8>),
    /// Remove it.
    Remove,
}

/// The Original Attributes item a rewrite appends.
pub struct Trace<'a> {
    /// Attribute Modification DateTime — the operation key.
    pub datetime: &'a str,
    pub modifying_system: &'a str,
}

/// Rewrite `view`'s file with `edits` applied, appending one Original
/// Attributes item that records the previous value of every edited element.
///
/// The new file is written beside the old one, fsynced, and renamed over it.
/// `sop_class` / `sop_uid` are only used for a legacy file without a Part-10
/// header, which gets one.
pub fn rewrite(
    view: &FileView,
    edits: &BTreeMap<Tag, Edit>,
    trace: &Trace,
    sop_class: &str,
    sop_uid: &str,
) -> Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let explicit = view.explicit;
    let head = view.head();

    // The previous values: the old elements verbatim, or empty for absent ones.
    let mut old_elements = Vec::new();
    for tag in edits.keys() {
        match view.raw(*tag) {
            Some(raw) => old_elements.extend_from_slice(raw),
            None => old_elements.extend(encode_empty(*tag, explicit)),
        }
    }
    let mut item = encode_sequence(TAG_MODIFIED_ATTRIBUTES_SEQUENCE, [old_elements.as_slice()], explicit);
    item.extend(encode_element(TAG_ATTRIBUTE_MODIFICATION_DATETIME, *b"DT", trace.datetime.as_bytes(), explicit));
    let system: String = trace.modifying_system.chars().filter(char::is_ascii).take(64).collect();
    item.extend(encode_element(TAG_MODIFYING_SYSTEM, *b"LO", system.as_bytes(), explicit));
    item.extend(encode_element(TAG_SOURCE_OF_PREVIOUS_VALUES, *b"LO", &[], explicit));
    item.extend(encode_element(TAG_REASON_FOR_MODIFICATION, *b"CS", b"CORRECT", explicit));

    let mut items: Vec<&[u8]> = view
        .original_attributes_items()?
        .into_iter()
        .map(|(s, e)| &head[s..e])
        .collect();
    items.push(&item);
    let original_attributes = encode_sequence(TAG_ORIGINAL_ATTRIBUTES_SEQUENCE, items, explicit);

    let mut all: BTreeMap<Tag, Edit> = edits.clone();
    all.insert(TAG_ORIGINAL_ATTRIBUTES_SEQUENCE, Edit::Set(original_attributes));
    for tag in GROUP_LENGTHS {
        if view.element(tag).is_some() {
            all.insert(tag, Edit::Remove);
        }
    }

    // Merge the old top-level elements with the edits, in tag order.
    let mut dataset = Vec::with_capacity(view.tail - view.dataset_offset + 1024);
    let mut pending = all.iter().peekable();
    for element in &view.elements {
        while let Some((tag, edit)) = pending.peek() {
            if **tag >= element.tag {
                break;
            }
            if let Edit::Set(bytes) = edit {
                dataset.extend_from_slice(bytes);
            }
            pending.next();
        }
        match pending.peek() {
            Some((tag, edit)) if **tag == element.tag => {
                if let Edit::Set(bytes) = edit {
                    dataset.extend_from_slice(bytes);
                }
                pending.next();
            }
            _ => dataset.extend_from_slice(element.raw(head)),
        }
    }
    for (_, edit) in pending {
        if let Edit::Set(bytes) = edit {
            dataset.extend_from_slice(bytes);
        }
    }

    let tmp = tmp_path_for(&view.path);
    let written = (|| -> Result<()> {
        let mut out = std::fs::File::create(&tmp)
            .with_context(|| format!("Cannot create {}", tmp.display()))?;
        if view.part10 {
            out.write_all(&head[..view.dataset_offset])?;
        } else {
            out.write_all(&part10_header(sop_class, sop_uid, &view.transfer_syntax)?)?;
        }
        out.write_all(&dataset)?;
        let mut old = std::fs::File::open(&view.path)?;
        old.seek(SeekFrom::Start(view.tail as u64))?;
        std::io::copy(&mut old, &mut out)?;
        out.sync_all()?;
        Ok(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.context(format!("Cannot write {}", tmp.display())));
    }
    replace_file(&tmp, &view.path)
}

/// Rename `tmp` over `dst`. On Windows the rename fails while another handle
/// has `dst` open (a retrieve streaming it), so it is retried briefly.
fn replace_file(tmp: &Path, dst: &Path) -> Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 10 && cfg!(windows) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(e) => {
                let _ = std::fs::remove_file(tmp);
                return Err(anyhow!("Cannot replace {}: {e}", dst.display()));
            }
        }
    }
}

#[cfg(test)]
#[path = "modify_tests.rs"]
mod tests;
