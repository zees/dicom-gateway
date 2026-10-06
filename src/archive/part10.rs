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
//! Part-10 file (de)serialization for on-disk archive files.
//!
//! Instances are stored as self-describing Part-10 streams (preamble + File
//! Meta + dataset) so the transfer syntax lives on disk. These helpers wrap a
//! bare dataset into that form, unwrap it back for retrieval, and decode stored
//! files during reconcile — transparently handling legacy bare-dataset files
//! written before the Part-10 switch.

use anyhow::{anyhow, Context, Result};
use dicom_object::meta::FileMetaTable;
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::{EXPLICIT_VR_LITTLE_ENDIAN, IMPLICIT_VR_LITTLE_ENDIAN};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use std::io::Cursor;
use std::path::Path;

use super::metadata::extract_instance_metadata;
use crate::backend::{FileSlice, Payload};

/// Reduce a UID to a filesystem-safe directory/file name component.
pub(super) fn sanitize_uid(uid: &str) -> String {
    uid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.').collect()
}

/// If `bytes` is a Part-10 stream (128-byte preamble + `DICM` + File Meta
/// group), parse the header and return `(transfer_syntax_uid, dataset_offset)`.
/// Returns `None` for a legacy bare dataset (no preamble/`DICM`), so files
/// written before the Part-10 switch are handled transparently.
pub(super) fn parse_part10_header(bytes: &[u8]) -> Option<(String, usize)> {
    if bytes.len() < 132 || &bytes[128..132] != b"DICM" {
        return None;
    }
    // `FileMetaTable::from_reader` expects the reader positioned at `DICM`.
    let mut cursor = Cursor::new(&bytes[128..]);
    let meta = FileMetaTable::from_reader(&mut cursor).ok()?;
    Some((meta.transfer_syntax().to_string(), 128 + cursor.position() as usize))
}

/// Read a stored archive file and return just the bare dataset bytes (the
/// in-message representation the retrieval paths expect). Part-10 files are
/// unwrapped via a zero-copy slice; legacy bare files are returned unchanged.
#[cfg(test)]
pub fn read_instance_bytes(path: &Path) -> Result<bytes::Bytes> {
    let bytes = bytes::Bytes::from(
        std::fs::read(path)
            .with_context(|| format!("Cannot read archive file: {}", path.display()))?,
    );
    Ok(unwrap_part10(bytes))
}

fn unwrap_part10(bytes: bytes::Bytes) -> bytes::Bytes {
    match parse_part10_header(&bytes) {
        Some((_, offset)) => bytes.slice(offset..),
        None => bytes,
    }
}

/// Stored files at least this large are sent from the file as they are read,
/// instead of being read into memory first.
pub const STREAM_FROM_FILE_MIN: u64 = 4 << 20;

/// Leading bytes read to find where the dataset starts. A File Meta group is
/// a few hundred bytes; one larger than this falls back to a whole read.
const HEADER_PROBE: usize = 64 << 10;

/// Open a stored archive file as the payload of a retrieve.
///
/// A small file is read whole, as before: one read, and the memory is freed
/// once it is sent. A large one stays in the file — only the header is read to
/// find the dataset — and is read chunk by chunk while it is sent, so a
/// retrieve of big RT Doses neither holds them in memory nor waits for the
/// whole read before the first byte goes out.
pub fn open_instance_payload(path: &Path) -> Result<Payload> {
    let context = || format!("Cannot read archive file: {}", path.display());
    let file = std::fs::File::open(path).with_context(context)?;
    let size = file.metadata().with_context(context)?.len();
    let whole = FileSlice::new(file, 0, size);
    if size < STREAM_FROM_FILE_MIN {
        return Ok(Payload::Memory(unwrap_part10(whole.read(0, size as usize).with_context(context)?)));
    }
    let head = whole.read(0, HEADER_PROBE).with_context(context)?;
    let offset = match parse_part10_header(&head) {
        Some((_, offset)) => offset as u64,
        // Part-10, but its File Meta group does not fit in the probe.
        None if head.len() >= 132 && &head[128..132] == b"DICM" => {
            return Ok(Payload::Memory(unwrap_part10(whole.read(0, size as usize).with_context(context)?)));
        }
        None => 0, // legacy bare dataset
    };
    Ok(Payload::File(whole.tail(offset)))
}

/// Sparse read of the indexed attributes only (stops before PixelData,
/// skips sequence payloads) — the reconcile indexer never needs more.
fn sparse_indexed_dataset(dataset: &[u8], ts_uid: &str) -> Result<InMemDicomObject> {
    use super::metadata::ARCHIVE_INDEXED_TAGS;
    use crate::dimse::scp::mapping::TAG_TREATMENT_SITE;
    crate::dimse::scp::pdu::read_sparse_dataset(
        dataset,
        ts_uid,
        ARCHIVE_INDEXED_TAGS,
        TAG_TREATMENT_SITE,
    )
}

/// Decode a stored archive file into an object plus its transfer syntax UID,
/// used by the reconcile indexer. For Part-10 files the transfer syntax is read
/// authoritatively from the File Meta group; for legacy bare files it is
/// inferred via [`decode_bare_dataset`]. Only the indexed attributes are
/// materialized, so a rebuild costs the per-file header region, not the
/// archive size; if the sparse read fails, the full decode is retried as a
/// safety net.
pub(super) fn decode_stored_dataset(bytes: &[u8]) -> Result<(InMemDicomObject, String)> {
    match parse_part10_header(bytes) {
        Some((ts_uid, offset)) => {
            let dataset = &bytes[offset..];
            match sparse_indexed_dataset(dataset, &ts_uid) {
                Ok(obj) => Ok((obj, ts_uid)),
                Err(sparse_err) => {
                    tracing::warn!(error = %sparse_err, "Sparse read failed; retrying with a full decode");
                    let fallback = IMPLICIT_VR_LITTLE_ENDIAN.erased();
                    let ts_obj = TransferSyntaxRegistry.get(&ts_uid).unwrap_or(&fallback);
                    let obj = InMemDicomObject::read_dataset_with_ts(Cursor::new(dataset), ts_obj)
                        .map_err(|e| anyhow!("Failed to decode Part-10 dataset ({ts_uid}): {e}"))?;
                    Ok((obj, ts_uid))
                }
            }
        }
        None => {
            let (obj, ts) = decode_bare_dataset(bytes)?;
            Ok((obj, ts.to_string()))
        }
    }
}

/// Decode a *legacy* bare DICOM dataset (no Part-10 file-meta header) whose
/// transfer syntax is unknown — as written by this gateway before the Part-10
/// storage switch. New files carry their transfer syntax in the File Meta
/// group and never reach this path.
///
/// The gateway only stored uncompressed datasets (DIMSE negotiates Explicit /
/// Implicit VR LE; DICOMWeb STOW datasets whose non-pixel elements are always
/// Explicit VR LE), so we try Explicit VR LE first, then Implicit VR LE, and
/// accept the first that both reads and carries the four required UIDs — a
/// mis-decode under the wrong syntax yields garbage tags/lengths and fails
/// either the read or that validation. Reads are sparse (indexed attributes
/// only), same as the Part-10 path.
/// Returns the parsed object and the inferred transfer-syntax UID.
fn decode_bare_dataset(bytes: &[u8]) -> Result<(InMemDicomObject, &'static str)> {
    let candidates = [EXPLICIT_VR_LITTLE_ENDIAN.uid(), IMPLICIT_VR_LITTLE_ENDIAN.uid()];
    let mut last_err: Option<anyhow::Error> = None;
    for ts_uid in candidates {
        match sparse_indexed_dataset(bytes, ts_uid) {
            // Require the mandatory UIDs to be present so a mis-decode under the
            // wrong syntax (which yields garbage) is rejected in favour of the next.
            Ok(obj) if extract_instance_metadata(&obj).is_ok() => return Ok((obj, ts_uid)),
            Ok(_) => last_err = Some(anyhow!("decoded as {ts_uid} but required UIDs missing")),
            Err(e) => last_err = Some(anyhow!("decode as {ts_uid} failed: {e}")),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("could not decode dataset")))
}
