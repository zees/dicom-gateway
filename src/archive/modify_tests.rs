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
//! The splice rewrite: decoded independently with dicom-rs, the new file
//! must equal the old one except for the edited elements and the new trace.

use super::*;
use dicom_core::value::{DataSetSequence, PixelFragmentSequence, Value};
use dicom_core::{DataElement, Length, PrimitiveValue, VR};
use dicom_core::header::Header;
use dicom_object::InMemDicomObject;
use tempfile::TempDir;

use crate::dimse::scp::pdu::encode_dataset;

const EXPLICIT: &str = "1.2.840.10008.1.2.1";
const IMPLICIT: &str = "1.2.840.10008.1.2";
const JPEG_BASELINE: &str = "1.2.840.10008.1.2.4.50";
const SOP_CLASS: &str = "1.2.840.10008.5.1.4.1.1.2";
const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);
const PRIVATE_CREATOR: Tag = Tag(0x0019, 0x0010);
const PRIVATE_SEQ: Tag = Tag(0x0019, 0x1001);

fn text(tag: Tag, vr: VR, value: &str) -> DataElement<InMemDicomObject> {
    DataElement::new(tag, vr, PrimitiveValue::from(value))
}

/// A CT-like dataset: patient module, a private sequence of undefined length
/// with a nested item, and pixel data (native, or one JPEG fragment).
fn dataset(encapsulated: bool, pixel_bytes: usize) -> InMemDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(text(Tag(0x0008, 0x0016), VR::UI, SOP_CLASS));
    obj.put(text(Tag(0x0008, 0x0018), VR::UI, "1.2.3.4.5.6"));
    obj.put(text(Tag(0x0008, 0x0060), VR::CS, "CT"));
    obj.put(text(TAG_PATIENT_NAME, VR::PN, "UNKNOWN^TRAUMA"));
    obj.put(text(TAG_PATIENT_ID, VR::LO, "TMP001"));
    obj.put(text(TAG_PATIENT_BIRTH_DATE, VR::DA, "19700101"));
    obj.put(text(TAG_PATIENT_SEX, VR::CS, "O"));
    obj.put(text(PRIVATE_CREATOR, VR::LO, "ACME 1.0"));
    let mut nested = InMemDicomObject::new_empty();
    nested.put(text(Tag(0x0019, 0x1002), VR::LO, "inner"));
    let mut item = InMemDicomObject::new_empty();
    item.put(text(Tag(0x0019, 0x1003), VR::LO, "outer"));
    item.put(DataElement::new(
        Tag(0x0019, 0x1004),
        VR::SQ,
        DataSetSequence::new(vec![nested], Length::UNDEFINED),
    ));
    obj.put(DataElement::new(PRIVATE_SEQ, VR::SQ, DataSetSequence::new(vec![item], Length::UNDEFINED)));
    obj.put(text(Tag(0x0020, 0x000D), VR::UI, "1.2.3"));
    obj.put(text(Tag(0x0020, 0x000E), VR::UI, "1.2.3.4"));
    obj.put(DataElement::new(Tag(0x0028, 0x0010), VR::US, PrimitiveValue::from(512u16)));
    let pixels: Vec<u8> = (0..pixel_bytes).map(|i| (i % 251) as u8).collect();
    if encapsulated {
        obj.put(DataElement::new(
            PIXEL_DATA,
            VR::OB,
            Value::PixelSequence(PixelFragmentSequence::new(vec![], vec![pixels])),
        ));
    } else {
        obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(pixels)));
    }
    obj
}

fn write_part10(dir: &TempDir, name: &str, obj: &InMemDicomObject, ts: &str) -> PathBuf {
    let path = dir.path().join(name);
    let mut bytes = part10_header(SOP_CLASS, "1.2.3.4.5.6", ts).unwrap();
    bytes.extend(encode_dataset(obj, ts).unwrap());
    std::fs::write(&path, bytes).unwrap();
    path
}

/// Decode a stored file with dicom-rs.
fn decode_file(path: &Path) -> (InMemDicomObject, String) {
    let bytes = std::fs::read(path).unwrap();
    let (ts, offset) = parse_part10_header(&bytes).expect("a Part-10 file");
    (decode_dataset(&bytes[offset..], &ts).unwrap(), ts)
}

fn str_of(obj: &InMemDicomObject, tag: Tag) -> String {
    obj.element(tag).unwrap().to_str().unwrap().trim().to_string()
}

fn name_and_id_edits(explicit: bool) -> BTreeMap<Tag, Edit> {
    let mut edits = BTreeMap::new();
    edits.insert(TAG_PATIENT_NAME, Edit::Set(encode_element(TAG_PATIENT_NAME, *b"PN", b"MUELLER^HANS", explicit)));
    edits.insert(TAG_PATIENT_ID, Edit::Set(encode_element(TAG_PATIENT_ID, *b"LO", b"P42", explicit)));
    edits
}

const TRACE: Trace = Trace { datetime: "20261006120000.000001+0200", modifying_system: "DICOM Gateway test" };

/// Every element of `before` except `changed` is in `after`, equal.
fn assert_rest_unchanged(before: &InMemDicomObject, after: &InMemDicomObject, changed: &[Tag]) {
    for element in before.iter() {
        if changed.contains(&element.tag()) {
            continue;
        }
        let other = after.element(element.tag()).unwrap_or_else(|_| panic!("{} is missing", element.tag()));
        // dicom-rs' `PartialEq` on nested objects compares more than the
        // content, so sequences are compared by their debug form.
        assert_eq!(format!("{:?}", element.value()), format!("{:?}", other.value()), "{} changed", element.tag());
    }
}

fn check_rewrite(ts: &str, encapsulated: bool, pixel_bytes: usize) {
    let dir = TempDir::new().unwrap();
    let path = write_part10(&dir, "a.dcm", &dataset(encapsulated, pixel_bytes), ts);
    let (before, _) = decode_file(&path);

    let view = FileView::open(&path, ts).unwrap();
    rewrite(&view, &name_and_id_edits(view.explicit), &TRACE, SOP_CLASS, "1.2.3.4.5.6").unwrap();

    let (after, after_ts) = decode_file(&path);
    assert_eq!(after_ts.trim_end_matches('\0'), ts);
    assert_eq!(str_of(&after, TAG_PATIENT_NAME), "MUELLER^HANS");
    assert_eq!(str_of(&after, TAG_PATIENT_ID), "P42");
    assert_rest_unchanged(&before, &after, &[TAG_PATIENT_NAME, TAG_PATIENT_ID]);

    let trace = after.element(TAG_ORIGINAL_ATTRIBUTES_SEQUENCE).unwrap();
    let items = trace.items().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(str_of(&items[0], TAG_ATTRIBUTE_MODIFICATION_DATETIME), TRACE.datetime);
    assert_eq!(str_of(&items[0], TAG_MODIFYING_SYSTEM), "DICOM Gateway test");
    assert_eq!(str_of(&items[0], TAG_REASON_FOR_MODIFICATION), "CORRECT");
    let previous = &items[0].element(TAG_MODIFIED_ATTRIBUTES_SEQUENCE).unwrap().items().unwrap()[0];
    assert_eq!(str_of(previous, TAG_PATIENT_NAME), "UNKNOWN^TRAUMA");
    assert_eq!(str_of(previous, TAG_PATIENT_ID), "TMP001");
    assert!(!dir.path().join("a.dcm.tmp").exists());
}

#[test]
fn explicit_native_rewrite_keeps_everything_else() {
    check_rewrite(EXPLICIT, false, 4096);
}

#[test]
fn implicit_native_rewrite_keeps_everything_else() {
    check_rewrite(IMPLICIT, false, 4096);
}

#[test]
fn encapsulated_pixel_data_is_kept_byte_for_byte() {
    check_rewrite(JPEG_BASELINE, true, 10_000);
}

/// Pixel data larger than the head probe: copied as a raw range.
#[test]
fn large_pixel_data_is_copied_raw() {
    check_rewrite(EXPLICIT, false, 3 << 20);
}

/// A header region larger than the probe falls back to reading the file.
#[test]
fn a_header_larger_than_the_probe_is_read_whole() {
    let dir = TempDir::new().unwrap();
    let mut obj = dataset(false, 64);
    obj.put(DataElement::new(Tag(0x0019, 0x1010), VR::OB, PrimitiveValue::from(vec![7u8; 2 << 20])));
    let path = write_part10(&dir, "a.dcm", &obj, EXPLICIT);
    let (before, _) = decode_file(&path);
    let view = FileView::open(&path, EXPLICIT).unwrap();
    rewrite(&view, &name_and_id_edits(true), &TRACE, SOP_CLASS, "1.2.3.4.5.6").unwrap();
    let (after, _) = decode_file(&path);
    assert_eq!(str_of(&after, TAG_PATIENT_ID), "P42");
    assert_rest_unchanged(&before, &after, &[TAG_PATIENT_NAME, TAG_PATIENT_ID]);
}

#[test]
fn a_second_rewrite_appends_a_second_trace_item() {
    let dir = TempDir::new().unwrap();
    let path = write_part10(&dir, "a.dcm", &dataset(false, 64), EXPLICIT);
    let view = FileView::open(&path, EXPLICIT).unwrap();
    rewrite(&view, &name_and_id_edits(true), &TRACE, SOP_CLASS, "1.2.3.4.5.6").unwrap();

    let view = FileView::open(&path, EXPLICIT).unwrap();
    let mut edits = BTreeMap::new();
    edits.insert(TAG_PATIENT_SEX, Edit::Set(encode_element(TAG_PATIENT_SEX, *b"CS", b"M", true)));
    edits.insert(TAG_ISSUER_OF_PATIENT_ID, Edit::Set(encode_element(TAG_ISSUER_OF_PATIENT_ID, *b"LO", b"HOSP", true)));
    let second = Trace { datetime: "20261006130000.000001+0200", modifying_system: "x" };
    rewrite(&view, &edits, &second, SOP_CLASS, "1.2.3.4.5.6").unwrap();

    let (after, _) = decode_file(&path);
    assert_eq!(str_of(&after, TAG_PATIENT_SEX), "M");
    assert_eq!(str_of(&after, TAG_ISSUER_OF_PATIENT_ID), "HOSP");
    let items = after.element(TAG_ORIGINAL_ATTRIBUTES_SEQUENCE).unwrap().items().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(str_of(&items[0], TAG_ATTRIBUTE_MODIFICATION_DATETIME), TRACE.datetime);
    let previous = &items[1].element(TAG_MODIFIED_ATTRIBUTES_SEQUENCE).unwrap().items().unwrap()[0];
    assert_eq!(str_of(previous, TAG_PATIENT_SEX), "O");
    // Absent before: recorded with an empty value.
    assert_eq!(str_of(previous, TAG_ISSUER_OF_PATIENT_ID), "");
}

#[test]
fn removing_an_element_drops_it() {
    let dir = TempDir::new().unwrap();
    let path = write_part10(&dir, "a.dcm", &dataset(false, 64), EXPLICIT);
    let view = FileView::open(&path, EXPLICIT).unwrap();
    let mut edits = BTreeMap::new();
    edits.insert(TAG_PATIENT_BIRTH_DATE, Edit::Remove);
    rewrite(&view, &edits, &TRACE, SOP_CLASS, "1.2.3.4.5.6").unwrap();
    let (after, _) = decode_file(&path);
    assert!(after.element(TAG_PATIENT_BIRTH_DATE).is_err());
}

#[test]
fn a_legacy_bare_file_gets_a_part10_header() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a.dcm");
    std::fs::write(&path, encode_dataset(&dataset(false, 64), IMPLICIT).unwrap()).unwrap();
    let view = FileView::open(&path, IMPLICIT).unwrap();
    rewrite(&view, &name_and_id_edits(false), &TRACE, SOP_CLASS, "1.2.3.4.5.6").unwrap();
    let (after, ts) = decode_file(&path);
    assert_eq!(ts.trim_end_matches('\0'), IMPLICIT);
    assert_eq!(str_of(&after, TAG_PATIENT_NAME), "MUELLER^HANS");
}

#[test]
fn deflated_files_are_refused() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("a.dcm");
    let mut bytes = part10_header(SOP_CLASS, "1.2.3.4.5.6", "1.2.840.10008.1.2.1.99").unwrap();
    bytes.extend([0u8; 64]);
    std::fs::write(&path, bytes).unwrap();
    assert!(FileView::open(&path, EXPLICIT).is_err());
}

#[test]
fn latin1_text_is_encoded_for_a_latin1_file() {
    assert_eq!(encode_text("Müller", &Charset::Latin1).unwrap().unwrap(), b"M\xfcller");
    assert!(encode_text("Мюллер", &Charset::Latin1).is_err());
    assert!(encode_text("Müller", &Charset::Default).unwrap().is_none());
    assert_eq!(encode_text("Müller", &Charset::Utf8).unwrap().unwrap(), "Müller".as_bytes());
}
