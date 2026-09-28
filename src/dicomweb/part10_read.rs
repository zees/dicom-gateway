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
//! Metadata, bulk data and frames read from a Part-10 file: shared by the
//! archive and the DIMSE retrieve cache, which both hold Part-10 files.
//!
//! [`read_metadata`] is a token-level read: bulk values are not read but
//! located (file offset and length), and the read stops at the top-level
//! pixel data, whose fragments are located the same way. Bulk data and frames
//! are then slices of the open file, read as they are sent.
//!
//! Datasets whose bytes are not the values as stored — deflated or big endian
//! — are decoded whole instead, and their bulk values are held in memory.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use dicom_core::{
    value::DataSetSequence,
    DataElement, DicomValue, Length, PrimitiveValue, Tag, VR,
};
use dicom_object::{meta::FileMetaTable, InMemDicomObject};
use dicom_parser::dataset::{lazy_read::LazyDataSetReader, DataToken, LazyDataToken};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};

use crate::backend::{FileSlice, Payload};
use crate::dicomweb::json::{
    self, bulk_set_of, is_bulk, is_pixel_tag, BulkSet, TagPath, DOUBLE_FLOAT_PIXEL_DATA, FLOAT_PIXEL_DATA,
    PIXEL_DATA,
};
use crate::error::GatewayError;

const EXTENDED_OFFSET_TABLE: Tag = Tag(0x7FE0, 0x0001);
const ITEM: Tag = Tag(0xFFFE, 0xE000);
const SEQUENCE_DELIMITER: Tag = Tag(0xFFFE, 0xE0DD);

/// Leading bytes read to find the File Meta group.
const HEADER_PROBE: usize = 64 << 10;

/// One fragment of encapsulated pixel data in the file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fragment {
    /// Where its item tag starts, which is what offset tables count from.
    pub item_pos: u64,
    /// Where its value starts.
    pub offset: u64,
    pub len: u64,
}

/// Where a bulk value is.
#[derive(Debug, Clone)]
pub enum BulkLocation {
    /// A value in the file.
    Native { offset: u64, len: u64 },
    /// Encapsulated pixel data in the file.
    Encapsulated { offset_table: Vec<u32>, fragments: Vec<Fragment> },
    /// A value decoded into memory (deflated and big endian files).
    Memory(Bytes),
    /// Encapsulated pixel data decoded into memory.
    MemoryFragments { offset_table: Vec<u32>, fragments: Vec<Bytes> },
}

/// What a metadata read learned about an instance.
pub struct InstanceMeta {
    /// Every element up to the pixel data; bulk elements have empty values.
    pub dataset: InMemDicomObject,
    /// The bulk elements, sent as `BulkDataURI`s.
    pub bulk: BulkSet,
    pub locations: HashMap<TagPath, BulkLocation>,
    pub transfer_syntax: String,
    /// The whole file, open; bulk values are slices of it. `None` for a
    /// dataset decoded from memory, whose bulk values are all in memory.
    file: Option<FileSlice>,
}

/// A bulk value or a set of frames, ready to send: each part is sent as the
/// concatenation of its pieces.
pub struct BulkValue {
    pub parts: Vec<Vec<Payload>>,
    /// The media type the data is stored as (PS3.18 table 8.7.3-5).
    pub media_type: &'static str,
    pub transfer_syntax: String,
    /// Uncompressed data, sendable as `application/octet-stream`.
    pub native: bool,
    /// Kept alive until the parts are sent: a retrieve cache entry's file,
    /// which is deleted when the last holder lets go. Declared last, so it is
    /// dropped after the parts' open files.
    pub guard: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
}

impl BulkValue {
    pub fn len(&self) -> u64 {
        self.parts.iter().flatten().map(Payload::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl InstanceMeta {
    pub fn uid(&self, tag: Tag) -> Option<String> {
        let s = self.dataset.element(tag).ok()?.to_str().ok()?;
        Some(s.trim_end_matches(['\0', ' ']).to_string())
    }

    pub fn sop_instance_uid(&self) -> Option<String> {
        self.uid(Tag(0x0008, 0x0018))
    }

    pub fn number_of_frames(&self) -> u32 {
        json::number_of_frames(&self.dataset)
    }

    /// The open file the metadata was read from.
    ///
    /// # Panics
    /// For a dataset decoded from memory, which has none.
    pub fn file(&self) -> &FileSlice {
        self.file.as_ref().expect("read from a file")
    }

    /// A dataset already decoded, its bulk values held in memory.
    pub fn from_dataset(dataset: InMemDicomObject, transfer_syntax: String) -> Self {
        let bulk = bulk_set_of(&dataset);
        let locations = memory_locations(&dataset, &bulk);
        InstanceMeta { dataset, bulk, locations, transfer_syntax, file: None }
    }

    /// Decode a bare dataset (no File Meta group) in `ts_uid`.
    pub fn from_bytes(dataset: &[u8], ts_uid: &str) -> Result<Self> {
        let ts = TransferSyntaxRegistry
            .get(ts_uid)
            .ok_or_else(|| anyhow!("unknown transfer syntax {ts_uid}"))?;
        let obj = InMemDicomObject::read_dataset_with_ts(io::Cursor::new(dataset), ts)
            .map_err(|e| anyhow!("Failed to decode dataset ({ts_uid}): {e}"))?;
        Ok(Self::from_dataset(obj, ts_uid.to_string()))
    }

    /// The instance as DICOM JSON.
    pub fn to_json(&self, uris: &json::InstanceBulk) -> serde_json::Value {
        json::to_json(&self.dataset, &self.bulk, uris)
    }
}

// ── Metadata ─────────────────────────────────────────────────────────────────

/// Read the metadata of the Part-10 file at `path`. `ts_hint` is the transfer
/// syntax of a legacy file without a File Meta group.
pub fn read_metadata(path: &Path, ts_hint: &str) -> Result<InstanceMeta> {
    let context = || format!("Cannot read {}", path.display());
    let file = std::fs::File::open(path).with_context(context)?;
    let size = file.metadata().with_context(context)?.len();
    let reader_file = file.try_clone().with_context(context)?;
    let whole = FileSlice::new(file, 0, size);

    let head = whole.read(0, HEADER_PROBE).with_context(context)?;
    let (ts_uid, dataset_start) = if head.len() >= 132 && &head[128..132] == b"DICM" {
        let mut cursor = io::Cursor::new(&head[128..]);
        let meta = FileMetaTable::from_reader(&mut cursor)
            .map_err(|e| anyhow!("Bad File Meta group in {}: {e}", path.display()))?;
        (meta.transfer_syntax().trim_end_matches('\0').to_string(), 128 + cursor.position())
    } else {
        (ts_hint.to_string(), 0)
    };

    // Only where the file holds the values as they are: not deflated, not
    // big endian.
    let lazy = TransferSyntaxRegistry.get(&ts_uid).is_some_and(|ts| {
        ts.endianness() == dicom_encoding::transfer_syntax::Endianness::Little
            && !matches!(ts.codec(), dicom_encoding::transfer_syntax::Codec::Dataset(_))
    });
    if lazy {
        match read_lazy(reader_file, &whole, dataset_start, &ts_uid) {
            Ok((dataset, bulk, locations)) => {
                return Ok(InstanceMeta { dataset, bulk, locations, transfer_syntax: ts_uid, file: Some(whole) });
            }
            Err(e) => tracing::warn!(error = %e, file = %path.display(), "Token-level metadata read failed; decoding the whole file"),
        }
    }
    read_whole(whole, dataset_start, ts_uid)
}

/// Counts what is read through it, so the walk knows where each value is.
struct Counting<R> {
    inner: R,
    pos: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.pos.set(self.pos.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for Counting<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let p = self.inner.seek(from)?;
        self.pos.set(p);
        Ok(p)
    }
}

enum Level {
    Seq { tag: Tag, path: TagPath, items: Vec<InMemDicomObject>, current: Option<InMemDicomObject> },
    Pixel { path: TagPath, offset_table: Option<Vec<u32>>, fragments: Vec<Fragment> },
}

type Walk = (InMemDicomObject, BulkSet, HashMap<TagPath, BulkLocation>);

fn read_lazy(file: std::fs::File, whole: &FileSlice, start: u64, ts_uid: &str) -> Result<Walk> {
    let ts = TransferSyntaxRegistry
        .get(ts_uid)
        .ok_or_else(|| anyhow!("unknown transfer syntax {ts_uid}"))?;
    let mut buffered = BufReader::new(file);
    buffered.seek(SeekFrom::Start(start))?;
    let pos = Rc::new(Cell::new(start));
    let source = Counting { inner: buffered, pos: Rc::clone(&pos) };
    let mut reader = LazyDataSetReader::new_with_ts(source, ts)
        .map_err(|e| anyhow!("Failed to open dataset reader: {e}"))?;

    let mut root = InMemDicomObject::new_empty();
    let mut stack: Vec<Level> = Vec::new();
    let mut bulk = BulkSet::new();
    let mut locations = HashMap::new();

    // The object new elements go into, and the path prefix of that object.
    fn parent<'a>(root: &'a mut InMemDicomObject, stack: &'a mut [Level]) -> &'a mut InMemDicomObject {
        match stack.last_mut() {
            Some(Level::Seq { current: Some(item), .. }) => item,
            _ => root,
        }
    }
    fn path_of(stack: &[Level], tag: Tag) -> TagPath {
        match stack.last() {
            Some(Level::Seq { path, items, .. }) => path.child(items.len(), tag),
            _ => TagPath::top(tag),
        }
    }

    while let Some(token) = reader.advance() {
        let token = token.map_err(|e| anyhow!("Dataset read error: {e}"))?;
        match token {
            LazyDataToken::SequenceStart { tag, .. } => {
                let path = path_of(&stack, tag);
                stack.push(Level::Seq { tag, path, items: Vec::new(), current: None });
            }
            LazyDataToken::ItemStart { .. } => {
                if let Some(Level::Seq { current, .. }) = stack.last_mut() {
                    *current = Some(InMemDicomObject::new_empty());
                }
            }
            LazyDataToken::ItemEnd => {
                if let Some(Level::Seq { current, items, .. }) = stack.last_mut()
                    && let Some(item) = current.take()
                {
                    items.push(item);
                }
            }
            LazyDataToken::SequenceEnd => match stack.pop() {
                Some(Level::Seq { tag, items, .. }) => {
                    let elem = DataElement::new(tag, VR::SQ, DataSetSequence::new(items, Length::UNDEFINED));
                    parent(&mut root, &mut stack).put(elem);
                }
                Some(Level::Pixel { path, offset_table, fragments }) => {
                    let offset_table = offset_table.unwrap_or_default();
                    locations.insert(path.clone(), BulkLocation::Encapsulated { offset_table, fragments });
                    bulk.insert(path);
                    parent(&mut root, &mut stack).put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::Empty));
                }
                None => bail!("unbalanced sequence delimiter"),
            },
            LazyDataToken::PixelSequenceStart => {
                let path = path_of(&stack, PIXEL_DATA);
                if stack.is_empty() {
                    // The top-level pixel data ends the read: its fragments
                    // are only located, straight from the file.
                    let (offset_table, fragments) = locate_fragments(whole, pos.get())?;
                    locations.insert(path.clone(), BulkLocation::Encapsulated { offset_table, fragments });
                    bulk.insert(path);
                    root.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::Empty));
                    break;
                }
                stack.push(Level::Pixel { path, offset_table: None, fragments: Vec::new() });
            }
            LazyDataToken::ElementHeader(_) => {}
            token @ LazyDataToken::LazyValue { .. } => {
                let LazyDataToken::LazyValue { header, .. } = &token else { unreachable!() };
                let (tag, vr, len) = (header.tag, header.vr, u64::from(header.len.0));
                let path = path_of(&stack, tag);
                if !header.len.is_defined() {
                    bail!("undefined length value at {path}");
                }
                if is_bulk(tag, vr, len) {
                    let offset = pos.get();
                    locations.insert(path.clone(), BulkLocation::Native { offset, len });
                    bulk.insert(path);
                    parent(&mut root, &mut stack).put(DataElement::new(tag, vr, PrimitiveValue::Empty));
                    if stack.is_empty() && is_pixel_tag(tag) {
                        break; // the value itself is never read
                    }
                    token.skip().map_err(|e| anyhow!("Failed to skip value at {offset}: {e}"))?;
                } else {
                    match token.into_owned().map_err(|e| anyhow!("Failed to read value of {tag}: {e}"))? {
                        DataToken::PrimitiveValue(value) => {
                            parent(&mut root, &mut stack).put(DataElement::new(tag, vr, value));
                        }
                        _ => bail!("unexpected token for {tag}"),
                    }
                }
            }
            token @ LazyDataToken::LazyItemValue { .. } => {
                let LazyDataToken::LazyItemValue { len, .. } = &token else { unreachable!() };
                let len = u64::from(*len);
                let offset = pos.get();
                match stack.last_mut() {
                    Some(Level::Pixel { offset_table: table @ None, .. }) => {
                        let DataToken::ItemValue(bytes) =
                            token.into_owned().map_err(|e| anyhow!("Failed to read offset table: {e}"))?
                        else {
                            bail!("unexpected offset table token")
                        };
                        *table = Some(u32s(&bytes));
                    }
                    Some(Level::Pixel { fragments, .. }) => {
                        fragments.push(Fragment { item_pos: offset - 8, offset, len });
                        token.skip().map_err(|e| anyhow!("Failed to skip fragment: {e}"))?;
                    }
                    _ => token.skip().map_err(|e| anyhow!("Failed to skip item value: {e}"))?,
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        bail!("dataset ended inside a sequence");
    }
    Ok((root, bulk, locations))
}

/// Walk the items of encapsulated pixel data starting at `pos`, right after
/// its element header, reading only item headers and the offset table.
fn locate_fragments(file: &FileSlice, mut pos: u64) -> Result<(Vec<u32>, Vec<Fragment>)> {
    let mut offset_table = None;
    let mut fragments = Vec::new();
    loop {
        let head = file.read(pos, 8)?;
        if head.len() < 8 {
            // A missing delimiter at the end of the file is tolerated.
            break;
        }
        let tag = Tag(u16::from_le_bytes([head[0], head[1]]), u16::from_le_bytes([head[2], head[3]]));
        let len = u64::from(u32::from_le_bytes([head[4], head[5], head[6], head[7]]));
        if tag == SEQUENCE_DELIMITER {
            break;
        }
        if tag != ITEM || len == 0xFFFF_FFFF {
            bail!("unexpected {tag} in encapsulated pixel data at {pos}");
        }
        if offset_table.is_none() {
            offset_table = Some(u32s(&file.read(pos + 8, len as usize)?));
        } else {
            fragments.push(Fragment { item_pos: pos, offset: pos + 8, len });
        }
        pos += 8 + len;
    }
    Ok((offset_table.unwrap_or_default(), fragments))
}

fn u32s(bytes: &[u8]) -> Vec<u32> {
    bytes.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Decode the whole dataset, for files whose bytes are not the values as
/// stored.
fn read_whole(whole: FileSlice, start: u64, ts_uid: String) -> Result<InstanceMeta> {
    let ts = TransferSyntaxRegistry
        .get(&ts_uid)
        .ok_or_else(|| anyhow!("unknown transfer syntax {ts_uid}"))?;
    let bytes = whole.tail(start).read(0, whole.len() as usize)?;
    let dataset = InMemDicomObject::read_dataset_with_ts(io::Cursor::new(&bytes[..]), ts)
        .map_err(|e| anyhow!("Failed to decode dataset ({ts_uid}): {e}"))?;
    Ok(InstanceMeta { file: Some(whole), ..InstanceMeta::from_dataset(dataset, ts_uid) })
}

/// Where each bulk value of a decoded dataset is: in memory.
fn memory_locations(dataset: &InMemDicomObject, bulk: &BulkSet) -> HashMap<TagPath, BulkLocation> {
    let mut locations = HashMap::new();
    for path in bulk {
        if let Some(elem) = element_at(dataset, path) {
            let location = match elem.value() {
                DicomValue::PixelSequence(seq) => BulkLocation::MemoryFragments {
                    offset_table: seq.offset_table().to_vec(),
                    fragments: seq.fragments().iter().map(|f| Bytes::from(f.clone())).collect(),
                },
                DicomValue::Primitive(v) => BulkLocation::Memory(Bytes::from(v.to_bytes().into_owned())),
                DicomValue::Sequence(_) => continue,
            };
            locations.insert(path.clone(), location);
        }
    }
    locations
}

fn element_at<'a>(obj: &'a InMemDicomObject, path: &TagPath) -> Option<&'a dicom_object::mem::InMemElement> {
    let (tag, steps) = path.steps();
    let mut elem = obj.element(tag).ok()?;
    for (item, tag) in steps {
        elem = elem.items()?.get(item)?.element(tag).ok()?;
    }
    Some(elem)
}

// ── Bulk data and frames ─────────────────────────────────────────────────────

/// The media type a transfer syntax's pixel data is sent as (PS3.18 table
/// 8.7.3-5), and whether it is native.
pub fn media_type_for_syntax(ts_uid: &str) -> (&'static str, bool) {
    match ts_uid {
        "1.2.840.10008.1.2.4.50" | "1.2.840.10008.1.2.4.51" | "1.2.840.10008.1.2.4.57"
        | "1.2.840.10008.1.2.4.70" => ("image/jpeg", false),
        "1.2.840.10008.1.2.4.80" | "1.2.840.10008.1.2.4.81" => ("image/jls", false),
        "1.2.840.10008.1.2.4.90" | "1.2.840.10008.1.2.4.91" => ("image/jp2", false),
        "1.2.840.10008.1.2.4.92" | "1.2.840.10008.1.2.4.93" => ("image/jpx", false),
        "1.2.840.10008.1.2.4.201" | "1.2.840.10008.1.2.4.202" | "1.2.840.10008.1.2.4.203" => ("image/jphc", false),
        "1.2.840.10008.1.2.5" => ("image/dicom-rle", false),
        "1.2.840.10008.1.2.4.100" | "1.2.840.10008.1.2.4.101" => ("video/mpeg", false),
        ts if ts.starts_with("1.2.840.10008.1.2.4.10") => ("video/mp4", false),
        ts if ts.starts_with("1.2.840.10008.1.2.4.") => ("image/jpeg", false),
        _ => ("application/octet-stream", true),
    }
}

impl InstanceMeta {
    fn native(&self, parts: Vec<Vec<Payload>>) -> BulkValue {
        BulkValue {
            parts,
            media_type: "application/octet-stream",
            transfer_syntax: self.transfer_syntax.clone(),
            native: true,
            guard: None,
        }
    }

    fn compressed(&self, parts: Vec<Vec<Payload>>) -> BulkValue {
        let (media_type, _) = media_type_for_syntax(&self.transfer_syntax);
        BulkValue { parts, media_type, transfer_syntax: self.transfer_syntax.clone(), native: false, guard: None }
    }

    /// The bulk value at `path`: one part, or one part per frame for
    /// encapsulated pixel data.
    pub fn read_bulk(&self, path: &TagPath) -> Result<BulkValue> {
        let location = self
            .locations
            .get(path)
            .ok_or_else(|| GatewayError::NotFound(format!("no bulk data at {path}")))?;
        match location {
            BulkLocation::Native { offset, len } => {
                Ok(self.native(vec![vec![Payload::File(self.file().slice(*offset, *len))]]))
            }
            BulkLocation::Memory(bytes) => Ok(self.native(vec![vec![Payload::Memory(bytes.clone())]])),
            BulkLocation::Encapsulated { .. } | BulkLocation::MemoryFragments { .. } => {
                let all: Vec<u32> = (1..=self.number_of_frames()).collect();
                self.read_frames(&all)
            }
        }
    }

    /// Frames of the pixel data, 1-based, as stored.
    pub fn read_frames(&self, frames: &[u32]) -> Result<BulkValue> {
        let count = self.number_of_frames();
        if let Some(bad) = frames.iter().find(|&&f| f == 0 || f > count) {
            return Err(GatewayError::NotFound(format!("frame {bad} does not exist; the instance has {count}")).into());
        }
        let location = [PIXEL_DATA, FLOAT_PIXEL_DATA, DOUBLE_FLOAT_PIXEL_DATA]
            .into_iter()
            .find_map(|tag| self.locations.get(&TagPath::top(tag)))
            .ok_or_else(|| GatewayError::NotFound("the instance has no pixel data".into()))?;
        match location {
            BulkLocation::Native { offset, len } => {
                let frame_len = self.native_frame_len(count, *len)?;
                let parts = frames
                    .iter()
                    .map(|&f| vec![Payload::File(self.file().slice(offset + u64::from(f - 1) * frame_len, frame_len))])
                    .collect();
                Ok(self.native(parts))
            }
            BulkLocation::Memory(bytes) => {
                let frame_len = self.native_frame_len(count, bytes.len() as u64)? as usize;
                let parts = frames
                    .iter()
                    .map(|&f| {
                        let start = (f as usize - 1) * frame_len;
                        vec![Payload::Memory(bytes.slice(start..start + frame_len))]
                    })
                    .collect();
                Ok(self.native(parts))
            }
            BulkLocation::Encapsulated { offset_table, fragments } => {
                let positions: Vec<u64> = fragments.iter().map(|f| f.item_pos).collect();
                let eot = self.extended_offsets()?;
                let map = frame_fragments(count, offset_table, eot.as_deref(), &positions)
                    .map_err(|e| anyhow!("{e} (SOP Instance {})", self.sop_instance_uid().unwrap_or_default()))?;
                let parts = frames
                    .iter()
                    .map(|&f| {
                        map[f as usize - 1]
                            .iter()
                            .map(|&i| Payload::File(self.file().slice(fragments[i].offset, fragments[i].len)))
                            .collect()
                    })
                    .collect();
                Ok(self.compressed(parts))
            }
            BulkLocation::MemoryFragments { offset_table, fragments } => {
                // Item positions as if written: each item is 8 bytes of header
                // plus its value.
                let mut positions = Vec::with_capacity(fragments.len());
                let mut pos = 0u64;
                for f in fragments {
                    positions.push(pos);
                    pos += 8 + f.len() as u64;
                }
                let eot = self.extended_offsets()?;
                let map = frame_fragments(count, offset_table, eot.as_deref(), &positions)
                    .map_err(|e| anyhow!("{e} (SOP Instance {})", self.sop_instance_uid().unwrap_or_default()))?;
                let parts = frames
                    .iter()
                    .map(|&f| map[f as usize - 1].iter().map(|&i| Payload::Memory(fragments[i].clone())).collect())
                    .collect();
                Ok(self.compressed(parts))
            }
        }
    }

    /// Float pixel data carries BitsAllocated 32 or 64, so one formula fits
    /// every pixel data element.
    fn native_frame_len(&self, count: u32, len: u64) -> Result<u64> {
        let frame_len = json::native_frame_len(&self.dataset)
        .or_else(|| (count == 1).then_some(len))
        .ok_or_else(|| anyhow!("cannot tell the frame size: image attributes missing or frames not byte aligned"))?;
        if frame_len * u64::from(count) > len {
            bail!("pixel data is {len} bytes, too short for {count} frame(s) of {frame_len}");
        }
        Ok(frame_len)
    }

    /// The Extended Offset Table, if the instance has one.
    fn extended_offsets(&self) -> Result<Option<Vec<u64>>> {
        let path = TagPath::top(EXTENDED_OFFSET_TABLE);
        let bytes: Vec<u8> = match self.locations.get(&path) {
            Some(BulkLocation::Native { offset, len }) => self.file().read_vec(*offset, *len as usize)?,
            Some(BulkLocation::Memory(bytes)) => bytes.to_vec(),
            Some(_) => return Ok(None),
            None => match self.dataset.element(EXTENDED_OFFSET_TABLE) {
                Ok(elem) => elem.to_bytes().map(|b| b.into_owned()).unwrap_or_default(),
                Err(_) => return Ok(None),
            },
        };
        // With an Extended Offset Table every frame is one fragment (PS3.5
        // A.4), so its lengths table adds nothing the items do not say.
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(bytes.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()))
    }
}

/// Which fragments (by index) make up each frame, trying in order: the
/// Extended Offset Table, the Basic Offset Table, one fragment per frame, and
/// all fragments as a single frame. `positions` are the fragments' item
/// positions; offsets count from the first of them.
fn frame_fragments(
    frames: u32,
    offset_table: &[u32],
    extended: Option<&[u64]>,
    positions: &[u64],
) -> Result<Vec<Vec<usize>>> {
    let frames = frames as usize;
    let Some(&base) = positions.first() else { bail!("encapsulated pixel data has no fragments") };
    let by_offsets = |offsets: Vec<u64>| -> Option<Vec<Vec<usize>>> {
        if offsets.len() != frames {
            return None;
        }
        let starts: Vec<usize> = offsets
            .iter()
            .map(|off| positions.iter().position(|&p| p - base == *off))
            .collect::<Option<_>>()?;
        let mut out = Vec::with_capacity(frames);
        for (i, &start) in starts.iter().enumerate() {
            let end = starts.get(i + 1).copied().unwrap_or(positions.len());
            if end <= start {
                return None;
            }
            out.push((start..end).collect());
        }
        Some(out)
    };
    if let Some(ext) = extended
        && let Some(map) = by_offsets(ext.to_vec())
    {
        return Ok(map);
    }
    if !offset_table.is_empty()
        && let Some(map) = by_offsets(offset_table.iter().map(|&o| u64::from(o)).collect())
    {
        return Ok(map);
    }
    if positions.len() == frames {
        return Ok((0..frames).map(|i| vec![i]).collect());
    }
    if frames == 1 {
        return Ok(vec![(0..positions.len()).collect()]);
    }
    bail!(
        "cannot split {} fragment(s) into {frames} frame(s): no usable offset table",
        positions.len()
    )
}

/// Encapsulated pixel data for tests and for building fixtures.
#[cfg(test)]
pub(crate) fn encapsulated(fragments: Vec<Vec<u8>>, offset_table: Vec<u32>) -> DataElement<InMemDicomObject> {
    use dicom_core::value::PixelFragmentSequence;
    DataElement::new(PIXEL_DATA, VR::OB, DicomValue::PixelSequence(PixelFragmentSequence::new(offset_table, fragments)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dicom_object::meta::FileMetaTableBuilder;

    pub(crate) const CT: &str = "1.2.840.10008.5.1.4.1.1.2";

    /// A multi-frame image: 2×2, 16 bits, `frames` frames, value `f` in frame f.
    pub(crate) fn image(sop: &str, frames: u32) -> InMemDicomObject {
        let mut obj = InMemDicomObject::new_empty();
        for (tag, vr, v) in [
            (Tag(0x0008, 0x0016), VR::UI, CT),
            (Tag(0x0008, 0x0018), VR::UI, sop),
            (Tag(0x0020, 0x000D), VR::UI, "1.2.3"),
            (Tag(0x0020, 0x000E), VR::UI, "1.2.3.4"),
            (Tag(0x0010, 0x0010), VR::PN, "Doe^Jane"),
        ] {
            obj.put(DataElement::new(tag, vr, PrimitiveValue::from(v)));
        }
        for (tag, v) in [(Tag(0x0028, 0x0010), 2u16), (Tag(0x0028, 0x0011), 2), (Tag(0x0028, 0x0100), 16), (Tag(0x0028, 0x0002), 1)] {
            obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(v)));
        }
        obj.put(DataElement::new(Tag(0x0028, 0x0008), VR::IS, PrimitiveValue::from(frames.to_string())));
        obj
    }

    pub(crate) fn native_pixels(frames: u32) -> Vec<u8> {
        (1..=frames).flat_map(|f| [f as u8; 8]).collect()
    }

    /// Write `obj` as a Part-10 file in `ts`.
    pub(crate) fn write_file(dir: &Path, name: &str, obj: &InMemDicomObject, ts: &str) -> std::path::PathBuf {
        let sop = obj.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
        let file = obj
            .clone()
            .with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(CT)
                    .media_storage_sop_instance_uid(sop)
                    .transfer_syntax(ts),
            )
            .unwrap();
        let path = dir.join(name);
        file.write_to_file(&path).unwrap();
        path
    }

    fn bytes_of(value: &BulkValue) -> Vec<Vec<u8>> {
        value
            .parts
            .iter()
            .map(|part| part.iter().flat_map(|p| p.bytes().unwrap().to_vec()).collect())
            .collect()
    }

    #[test]
    fn a_native_file_gives_metadata_bulk_data_and_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut obj = image("1.1", 3);
        obj.put(DataElement::new(Tag(0x0009, 0x1010), VR::OB, PrimitiveValue::from(vec![5u8; 3000])));
        obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(native_pixels(3))));
        for ts in ["1.2.840.10008.1.2.1", "1.2.840.10008.1.2"] {
            let path = write_file(dir.path(), "a.dcm", &obj, ts);
            let meta = read_metadata(&path, "").unwrap();
            assert_eq!(meta.transfer_syntax, ts);
            assert_eq!(meta.number_of_frames(), 3);
            let uris = json::BulkUris::new("http://gw").instance("1.2.3", "1.2.3.4", "1.1");
            let json = meta.to_json(&uris);
            assert_eq!(json["00100010"]["Value"][0]["Alphabetic"], "Doe^Jane");
            assert!(json["00091010"]["BulkDataURI"].is_string());
            assert!(json["7FE00010"]["BulkDataURI"].as_str().unwrap().ends_with("/bulkdata/7FE00010"));

            let private = meta.read_bulk(&TagPath::parse("00091010").unwrap()).unwrap();
            assert_eq!(bytes_of(&private), vec![vec![5u8; 3000]]);
            let pixels = meta.read_bulk(&TagPath::top(PIXEL_DATA)).unwrap();
            assert_eq!(bytes_of(&pixels), vec![native_pixels(3)]);
            let frames = meta.read_frames(&[3, 1]).unwrap();
            assert!(frames.native);
            assert_eq!(bytes_of(&frames), vec![vec![3u8; 8], vec![1u8; 8]]);
            assert!(meta.read_frames(&[4]).is_err());
            assert!(meta.read_bulk(&TagPath::parse("00100010").unwrap()).is_err());
        }
    }

    #[test]
    fn encapsulated_frames_come_from_offset_tables_or_one_fragment_each() {
        let dir = tempfile::tempdir().unwrap();
        let jls = "1.2.840.10008.1.2.4.80";
        // One fragment per frame, no offset table.
        let mut obj = image("2.1", 2);
        obj.put(encapsulated(vec![vec![1, 1], vec![2, 2, 2, 2]], vec![]));
        let meta = read_metadata(&write_file(dir.path(), "b.dcm", &obj, jls), "").unwrap();
        let frames = meta.read_frames(&[2]).unwrap();
        assert_eq!((frames.media_type, frames.native), ("image/jls", false));
        assert_eq!(bytes_of(&frames), vec![vec![2u8; 4]]);

        // Two frames over three fragments, split by the Basic Offset Table:
        // frame 2 starts at the third item (8+2 + 8+2 bytes in).
        let mut obj = image("2.2", 2);
        obj.put(encapsulated(vec![vec![1, 1], vec![1, 1], vec![2, 2]], vec![0, 20]));
        let meta = read_metadata(&write_file(dir.path(), "c.dcm", &obj, jls), "").unwrap();
        assert_eq!(bytes_of(&meta.read_frames(&[1, 2]).unwrap()), vec![vec![1u8; 4], vec![2u8; 2]]);
        // Bulk data of encapsulated pixel data is its frames.
        assert_eq!(meta.read_bulk(&TagPath::top(PIXEL_DATA)).unwrap().parts.len(), 2);

        // A single frame over several fragments.
        let mut obj = image("2.3", 1);
        obj.put(encapsulated(vec![vec![1, 1], vec![2, 2]], vec![]));
        let meta = read_metadata(&write_file(dir.path(), "d.dcm", &obj, jls), "").unwrap();
        assert_eq!(bytes_of(&meta.read_frames(&[1]).unwrap()), vec![vec![1, 1, 2, 2]]);

        // Three fragments for two frames and no table: an error.
        let mut obj = image("2.4", 2);
        obj.put(encapsulated(vec![vec![1, 1], vec![1, 1], vec![2, 2]], vec![]));
        let meta = read_metadata(&write_file(dir.path(), "e.dcm", &obj, jls), "").unwrap();
        assert!(meta.read_frames(&[1]).is_err());
    }

    #[test]
    fn the_extended_offset_table_is_used_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut obj = image("3.1", 2);
        let eot: Vec<u8> = [0u64, 10].iter().flat_map(|o| o.to_le_bytes()).collect();
        obj.put(DataElement::new(EXTENDED_OFFSET_TABLE, VR::OV, PrimitiveValue::from(eot)));
        // A wrong Basic Offset Table would split differently.
        obj.put(encapsulated(vec![vec![1, 1], vec![2, 2]], vec![0, 0]));
        let meta = read_metadata(&write_file(dir.path(), "f.dcm", &obj, "1.2.840.10008.1.2.4.90"), "").unwrap();
        assert_eq!(bytes_of(&meta.read_frames(&[2]).unwrap()), vec![vec![2u8, 2]]);
    }

    #[test]
    fn nested_sequences_are_kept_with_their_bulk_data_located() {
        let dir = tempfile::tempdir().unwrap();
        let mut item = InMemDicomObject::new_empty();
        item.put(DataElement::new(Tag(0x3006, 0x0050), VR::DS, PrimitiveValue::from("1.5\\2.25\\3")));
        item.put(DataElement::new(Tag(0x0018, 0x1072), VR::OB, PrimitiveValue::from(vec![4u8; 2048])));
        let mut obj = image("4.1", 1);
        obj.put(json::sequence(Tag(0x3006, 0x0039), vec![InMemDicomObject::new_empty(), item]));
        let path = write_file(dir.path(), "g.dcm", &obj, "1.2.840.10008.1.2.1");
        let meta = read_metadata(&path, "").unwrap();
        let uris = json::BulkUris::new("http://gw").instance("1", "2", "3");
        let json = meta.to_json(&uris);
        let item = &json["30060039"]["Value"][1];
        assert_eq!(item["30060050"]["Value"], serde_json::json!([1.5, 2.25, 3]));
        assert!(item["00181072"]["BulkDataURI"].as_str().unwrap().ends_with("/30060039/1/00181072"));
        let value = meta.read_bulk(&TagPath::parse("30060039/1/00181072").unwrap()).unwrap();
        assert_eq!(bytes_of(&value), vec![vec![4u8; 2048]]);
    }

    #[test]
    fn a_deflated_file_is_decoded_whole() {
        let dir = tempfile::tempdir().unwrap();
        let mut obj = image("5.1", 2);
        obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(native_pixels(2))));
        let path = dir.path().join("h.dcm");
        let file = obj
            .with_meta(
                FileMetaTableBuilder::new()
                    .media_storage_sop_class_uid(CT)
                    .media_storage_sop_instance_uid("5.1")
                    .transfer_syntax("1.2.840.10008.1.2.1.99"),
            )
            .unwrap();
        if file.write_to_file(&path).is_err() {
            return; // no deflate support compiled in
        }
        let meta = read_metadata(&path, "").unwrap();
        assert_eq!(bytes_of(&meta.read_frames(&[2]).unwrap()), vec![vec![2u8; 8]]);
    }

    #[test]
    fn media_types_follow_the_transfer_syntax() {
        assert_eq!(media_type_for_syntax("1.2.840.10008.1.2.4.50"), ("image/jpeg", false));
        assert_eq!(media_type_for_syntax("1.2.840.10008.1.2.4.201"), ("image/jphc", false));
        assert_eq!(media_type_for_syntax("1.2.840.10008.1.2.5"), ("image/dicom-rle", false));
        assert_eq!(media_type_for_syntax("1.2.840.10008.1.2.1"), ("application/octet-stream", true));
    }
}
