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
//! Part-10 helpers shared by the DICOMweb client and server:
//! meta-only parsing of `application/dicom` parts and parse-free synthesis
//! of Part-10 headers. Dataset bytes are never decoded or re-encoded here —
//! both directions pass them through verbatim.

use anyhow::{anyhow, Result};
use dicom_object::{FileMetaTable, FileMetaTableBuilder};

use crate::backend::InstanceData;

const DICM_MAGIC: &[u8] = b"DICM";
const PREAMBLE_LEN: usize = 128;

/// Extract an instance from a Part-10 part by parsing only its File Meta group.
///
/// Everything needed for forwarding — SOP Class/Instance UID and transfer
/// syntax — lives in the meta group; the bytes after it are the dataset in
/// exactly that transfer syntax and are passed through without decoding.
/// The 128-byte preamble is optional (servers normally send it).
pub(crate) fn parse_part(data: bytes::Bytes) -> Result<InstanceData> {
    let meta_start = if data.len() >= DICM_MAGIC.len() && data[..DICM_MAGIC.len()] == *DICM_MAGIC {
        0
    } else if data.len() >= PREAMBLE_LEN + DICM_MAGIC.len()
        && data[PREAMBLE_LEN..PREAMBLE_LEN + DICM_MAGIC.len()] == *DICM_MAGIC
    {
        PREAMBLE_LEN
    } else {
        return Err(anyhow!(
            "multipart payload is not a DICOM file: missing DICM magic code"
        ));
    };

    let mut cursor = std::io::Cursor::new(&data[meta_start..]);
    let meta = FileMetaTable::from_reader(&mut cursor)
        .map_err(|e| anyhow!("Failed to parse file meta group from DICOM part: {}", e))?;
    // from_reader consumes exactly the magic code + meta group (bounded by the
    // group length element), so the cursor now points at the dataset.
    let dataset_start = meta_start + cursor.position() as usize;

    Ok(InstanceData {
        sop_class_uid: meta.media_storage_sop_class_uid().to_string(),
        sop_instance_uid: meta.media_storage_sop_instance_uid().to_string(),
        transfer_syntax: meta.transfer_syntax().to_string(),
        // Zero-copy view past the preamble + meta group.
        payload: data.slice(dataset_start..).into(),
    })
}

/// Build the Part-10 header (128-byte preamble, `DICM` magic, File Meta group)
/// for an instance, synthesized from its SOP identifiers and transfer syntax.
pub(crate) fn part10_header(
    sop_class_uid: &str,
    sop_instance_uid: &str,
    transfer_syntax: &str,
) -> Result<Vec<u8>> {
    let meta = FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(sop_class_uid)
        .media_storage_sop_instance_uid(sop_instance_uid)
        .transfer_syntax(transfer_syntax)
        .build()
        .map_err(|e| anyhow!(
            "Failed to build file meta group for instance {sop_instance_uid}: {e}",
        ))?;
    let mut head = Vec::with_capacity(128 + 4 + 256);
    head.extend_from_slice(&[0u8; 128]);
    head.extend_from_slice(DICM_MAGIC);
    meta.write(&mut head).map_err(|e| anyhow!(
        "Failed to encode file meta group for instance {sop_instance_uid}: {e}",
    ))?;
    Ok(head)
}

/// [`part10_header`] for an [`InstanceData`].
pub(crate) fn instance_part10_header(instance: &InstanceData) -> Result<Vec<u8>> {
    part10_header(
        &instance.sop_class_uid,
        &instance.sop_instance_uid,
        &instance.transfer_syntax,
    )
}

#[cfg(test)]
mod tests {
    use dicom_object::FileDicomObject;

    use super::*;

    /// The dataset must be forwarded byte-identical: everything after the
    /// preamble + File Meta group, without any decode/re-encode round trip.
    #[test]
    fn parse_part_passes_dataset_bytes_through_verbatim() {
        use dicom_core::{DataElement, PrimitiveValue, Tag, VR};

        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid("1.2.840.10008.5.1.4.1.1.2")
            .media_storage_sop_instance_uid("1.2.3.4")
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .expect("build file meta");
        let mut file_obj = FileDicomObject::new_empty_with_meta(meta);
        file_obj.put(DataElement::new(
            Tag(0x0008, 0x0018),
            VR::UI,
            PrimitiveValue::Str("1.2.3.4".to_string()),
        ));
        file_obj.put(DataElement::new(
            Tag(0x0020, 0x4000),
            VR::LT,
            PrimitiveValue::Str("comment payload".to_string()),
        ));

        let mut expected = Vec::new();
        file_obj.write_dataset(&mut expected).expect("write dataset");
        let mut part = Vec::new();
        file_obj.write_all(&mut part).expect("write part");

        let instance = parse_part(part.into()).unwrap();
        assert_eq!(instance.sop_instance_uid, "1.2.3.4");
        assert!(!expected.is_empty());
        assert_eq!(instance.payload.bytes().unwrap(), expected);
    }

    #[test]
    fn parse_part_accepts_missing_preamble() {
        let part = make_dicom_part("1.2.840.10008.5.1.4.1.1.2", "1.2.3.5");
        let no_preamble = part[128..].to_vec(); // starts directly at "DICM"

        let instance = parse_part(no_preamble.into()).unwrap();
        assert_eq!(instance.sop_instance_uid, "1.2.3.5");
        assert_eq!(instance.transfer_syntax, "1.2.840.10008.1.2.1");
    }

    #[test]
    fn parse_part_rejects_non_dicom_payload() {
        assert!(parse_part(bytes::Bytes::from_static(b"this is not dicom")).is_err());
    }

    /// `part10_header` + dataset must round-trip through `parse_part`.
    #[test]
    fn part10_header_round_trips_through_parse_part() {
        let instance = InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.481.2".to_string(),
            sop_instance_uid: "9.8.7".to_string(),
            transfer_syntax: "1.2.840.10008.1.2".to_string(),
            payload: bytes::Bytes::from_static(b"raw_dataset_payload").into(),
        };
        let mut part = instance_part10_header(&instance).unwrap();
        part.extend_from_slice(&instance.payload.bytes().unwrap());

        let parsed = parse_part(part.into()).unwrap();
        assert_eq!(parsed.sop_class_uid, instance.sop_class_uid);
        assert_eq!(parsed.sop_instance_uid, instance.sop_instance_uid);
        assert_eq!(parsed.transfer_syntax, instance.transfer_syntax);
        assert_eq!(parsed.payload.bytes().unwrap(), instance.payload.bytes().unwrap());
    }

    pub(super) fn make_dicom_part(sop_class_uid: &str, sop_instance_uid: &str) -> Vec<u8> {
        let meta = FileMetaTableBuilder::new()
            .media_storage_sop_class_uid(sop_class_uid)
            .media_storage_sop_instance_uid(sop_instance_uid)
            .transfer_syntax("1.2.840.10008.1.2.1")
            .build()
            .expect("build file meta");
        let file_obj = FileDicomObject::new_empty_with_meta(meta);
        let mut bytes = Vec::new();
        file_obj.write_all(&mut bytes).expect("write DICOM");
        bytes
    }
}
