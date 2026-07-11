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
use dicom_object::meta::{FileMetaTable, FileMetaTableBuilder};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::{EXPLICIT_VR_LITTLE_ENDIAN, IMPLICIT_VR_LITTLE_ENDIAN};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use std::io::Cursor;
use std::path::Path;

use super::metadata::extract_instance_metadata;

/// Reduce a UID to a filesystem-safe directory/file name component.
pub(super) fn sanitize_uid(uid: &str) -> String {
    uid.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.').collect()
}

/// Wrap a bare dataset (already encoded in `transfer_syntax`) into a Part-10
/// byte stream: 128-byte preamble + `DICM` + File Meta group + the dataset
/// copied verbatim. No re-encoding of the dataset occurs, so the exact stored
/// bytes (including any encapsulated pixel data) are preserved.
pub(super) fn wrap_part10(
    dataset: &[u8],
    transfer_syntax: &str,
    sop_class_uid: &str,
    sop_instance_uid: &str,
) -> Result<Vec<u8>> {
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(sop_class_uid)
        .media_storage_sop_instance_uid(sop_instance_uid)
        .transfer_syntax(transfer_syntax)
        .build()
        .context("Failed to build DICOM File Meta")?;
    let mut out = Vec::with_capacity(132 + dataset.len() + 64);
    out.extend_from_slice(&[0u8; 128]); // preamble
    out.extend_from_slice(b"DICM");
    meta.write(&mut out).context("Failed to write DICOM File Meta")?;
    out.extend_from_slice(dataset);
    Ok(out)
}

/// If `bytes` is a Part-10 stream (128-byte preamble + `DICM` + File Meta
/// group), parse the header and return `(transfer_syntax_uid, dataset_offset)`.
/// Returns `None` for a legacy bare dataset (no preamble/`DICM`), so files
/// written before the Part-10 switch are handled transparently.
fn parse_part10_header(bytes: &[u8]) -> Option<(String, usize)> {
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
/// unwrapped; legacy bare files are returned unchanged.
pub fn read_instance_bytes(path: &Path) -> Result<Vec<u8>> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Cannot read archive file: {}", path.display()))?;
    Ok(match parse_part10_header(&bytes) {
        Some((_, offset)) => bytes[offset..].to_vec(),
        None => bytes,
    })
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
