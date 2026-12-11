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
//! `Dataset`: a DICOM dataset as pipeline scripts see it.
//!
//! An incoming instance is decoded only when the script first looks past
//! its SOP Class and Instance UID, so a hook that skips most instances costs
//! nothing for them. Copies share the decoded object until one of them is
//! changed.

use std::sync::Arc;

use anyhow::{anyhow, Result};
use dicom_core::dictionary::{DataDictionary, DataDictionaryEntry};
use dicom_core::header::Header;
use dicom_core::value::{DataSetSequence, Value};
use dicom_core::{DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_dictionary_std::{tags, StandardDataDictionary};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use rhai::{Array, Dynamic, Engine, EvalAltResult};

use crate::backend::InstanceData;
use crate::dimse::EXPLICIT_VR_LE;

pub type ScriptResult<T> = Result<T, Box<EvalAltResult>>;

fn script_err(message: impl Into<String>) -> Box<EvalAltResult> {
    message.into().into()
}

#[derive(Clone)]
pub struct Dataset {
    /// The received instance, until it is decoded.
    origin: Option<Arc<InstanceData>>,
    obj: Option<Arc<InMemDicomObject>>,
    /// Transfer syntax it came in (or was loaded) in; `None` for a new one.
    ts: Option<String>,
}

impl Dataset {
    /// An empty dataset, encoded in Explicit VR Little Endian when emitted.
    pub fn new() -> Self {
        Self { origin: None, obj: Some(Arc::new(InMemDicomObject::new_empty())), ts: None }
    }

    pub fn from_instance(instance: &InstanceData) -> Self {
        Self { origin: Some(Arc::new(instance.clone())), obj: None, ts: Some(instance.transfer_syntax.clone()) }
    }

    pub fn from_object(obj: InMemDicomObject, ts: Option<String>) -> Self {
        Self { origin: None, obj: Some(Arc::new(obj)), ts }
    }

    /// Whether the dataset is still exactly the received instance.
    pub fn untouched(&self) -> Option<&InstanceData> {
        if self.obj.is_none() { self.origin.as_deref() } else { None }
    }

    fn decode(&mut self) -> ScriptResult<()> {
        if self.obj.is_none() {
            let origin = self.origin.as_ref().ok_or_else(|| script_err("empty dataset"))?;
            let obj = decode_instance(origin).map_err(|e| script_err(e.to_string()))?;
            self.obj = Some(Arc::new(obj));
        }
        Ok(())
    }

    pub fn object(&mut self) -> ScriptResult<&InMemDicomObject> {
        self.decode()?;
        Ok(self.obj.as_deref().expect("decoded"))
    }

    fn object_mut(&mut self) -> ScriptResult<&mut InMemDicomObject> {
        self.decode()?;
        self.origin = None;
        Ok(Arc::make_mut(self.obj.as_mut().expect("decoded")))
    }

    /// A top-level UID, without decoding a received instance for it.
    fn uid(&mut self, tag: Tag) -> ScriptResult<String> {
        if self.obj.is_none()
            && let Some(origin) = &self.origin
        {
            return Ok(match tag {
                tags::SOP_CLASS_UID => origin.sop_class_uid.clone(),
                _ => origin.sop_instance_uid.clone(),
            });
        }
        Ok(string_of(self.object()?, tag).unwrap_or_default())
    }
}

/// Decode an instance's bare dataset.
pub fn decode_instance(instance: &InstanceData) -> Result<InMemDicomObject> {
    let bytes = instance.payload.bytes()?;
    let ts = TransferSyntaxRegistry
        .get(&instance.transfer_syntax)
        .ok_or_else(|| anyhow!("unknown transfer syntax {}", instance.transfer_syntax))?;
    InMemDicomObject::read_dataset_with_ts(std::io::Cursor::new(&bytes[..]), ts)
        .map_err(|e| anyhow!("cannot decode {}: {e}", instance.sop_instance_uid))
}

/// Encode a dataset for the backend: unchanged bytes if the script did not
/// touch it, otherwise in its own transfer syntax (Explicit VR Little Endian
/// for one the script made).
pub fn encode(ds: &mut Dataset) -> Result<InstanceData> {
    if let Some(instance) = ds.untouched() {
        return Ok(instance.clone());
    }
    let ts = ds.ts.clone().unwrap_or_else(|| EXPLICIT_VR_LE.to_string());
    let obj = ds.object().map_err(|e| anyhow!("{e}"))?;
    let sop_class_uid = string_of(obj, tags::SOP_CLASS_UID).ok_or_else(|| anyhow!("no SOP Class UID"))?;
    let sop_instance_uid = string_of(obj, tags::SOP_INSTANCE_UID).ok_or_else(|| anyhow!("no SOP Instance UID"))?;
    let bytes = crate::dimse::scp::pdu::encode_dataset(obj, &ts)?;
    Ok(InstanceData { sop_class_uid, sop_instance_uid, transfer_syntax: ts, payload: bytes.into() })
}

/// A string value, trimmed of padding; `None` if absent or empty.
pub fn string_of(obj: &InMemDicomObject, tag: Tag) -> Option<String> {
    let value = obj.get(tag)?.to_str().ok()?;
    let value = value.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!value.is_empty()).then(|| value.to_string())
}

/// `"SeriesDescription"`, `"(0008,103E)"`, `"0008,103E"` or `"0008103E"`.
pub fn parse_tag(tag: &str) -> ScriptResult<Tag> {
    let t = tag.trim();
    let hex = t.trim_start_matches('(').trim_end_matches(')').replace(',', "");
    if hex.len() == 8 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        let group = u16::from_str_radix(&hex[..4], 16).expect("hex");
        let element = u16::from_str_radix(&hex[4..], 16).expect("hex");
        return Ok(Tag(group, element));
    }
    StandardDataDictionary
        .by_name(t)
        .map(|e| e.tag())
        .ok_or_else(|| script_err(format!("unknown tag {tag:?}")))
}

fn tag_string(tag: Tag) -> String {
    format!("{:04X}{:04X}", tag.group(), tag.element())
}

fn is_binary(vr: VR) -> bool {
    matches!(vr, VR::OB | VR::OW | VR::OF | VR::OD | VR::OL | VR::OV | VR::UN)
}

/// A script value as a primitive value of `vr`.
fn primitive(vr: VR, value: &Dynamic) -> ScriptResult<PrimitiveValue> {
    let values: Vec<Dynamic> = match value.clone().into_array() {
        Ok(array) => array,
        Err(_) => vec![value.clone()],
    };
    let as_str = |v: &Dynamic| -> ScriptResult<String> {
        if let Ok(s) = v.clone().into_immutable_string() {
            Ok(s.to_string())
        } else if let Ok(i) = v.as_int() {
            Ok(i.to_string())
        } else if let Ok(f) = v.as_float() {
            Ok(f.to_string())
        } else {
            Err(script_err(format!("cannot write a {} as {vr:?}", v.type_name())))
        }
    };
    let as_f64 = |v: &Dynamic| -> ScriptResult<f64> {
        if let Ok(i) = v.as_int() {
            Ok(i as f64)
        } else if let Ok(f) = v.as_float() {
            Ok(f)
        } else {
            as_str(v)?.trim().parse().map_err(|_| script_err(format!("{vr:?} needs a number")))
        }
    };
    let ints = |values: &[Dynamic]| -> ScriptResult<Vec<i64>> {
        values.iter().map(|v| as_f64(v).map(|f| f as i64)).collect()
    };
    Ok(match vr {
        VR::AE | VR::AS | VR::CS | VR::DA | VR::DS | VR::DT | VR::IS | VR::LO | VR::LT | VR::PN | VR::SH
        | VR::ST | VR::TM | VR::UC | VR::UI | VR::UR | VR::UT => {
            let strings = values.iter().map(as_str).collect::<ScriptResult<Vec<_>>>()?;
            PrimitiveValue::from(strings.join("\\"))
        }
        VR::OB => PrimitiveValue::U8(ints(&values)?.into_iter().map(|i| i as u8).collect()),
        VR::US | VR::OW => PrimitiveValue::U16(ints(&values)?.into_iter().map(|i| i as u16).collect()),
        VR::UL => PrimitiveValue::U32(ints(&values)?.into_iter().map(|i| i as u32).collect()),
        VR::UV => PrimitiveValue::U64(ints(&values)?.into_iter().map(|i| i as u64).collect()),
        VR::SS => PrimitiveValue::I16(ints(&values)?.into_iter().map(|i| i as i16).collect()),
        VR::SL => PrimitiveValue::I32(ints(&values)?.into_iter().map(|i| i as i32).collect()),
        VR::SV => PrimitiveValue::I64(ints(&values)?.into_iter().collect()),
        VR::FL => PrimitiveValue::F32(values.iter().map(|v| as_f64(v).map(|f| f as f32)).collect::<ScriptResult<_>>()?),
        VR::FD => PrimitiveValue::F64(values.iter().map(as_f64).collect::<ScriptResult<_>>()?),
        other => return Err(script_err(format!("writing {other:?} values is not supported"))),
    })
}

fn items_to_datasets(items: &[InMemDicomObject], ts: &Option<String>) -> Array {
    items.iter().map(|i| Dynamic::from(Dataset::from_object(i.clone(), ts.clone()))).collect()
}

/// Register `Dataset` and its methods.
pub fn register(engine: &mut Engine) {
    engine.register_type_with_name::<Dataset>("Dataset");
    engine.register_fn("new_dataset", Dataset::new);

    engine.register_get("sop_class", |ds: &mut Dataset| ds.uid(tags::SOP_CLASS_UID));
    engine.register_get("sop_instance_uid", |ds: &mut Dataset| ds.uid(tags::SOP_INSTANCE_UID));
    engine.register_get("transfer_syntax", |ds: &mut Dataset| -> String { ds.ts.clone().unwrap_or_default() });

    engine.register_fn("has", |ds: &mut Dataset, tag: &str| -> ScriptResult<bool> {
        let tag = parse_tag(tag)?;
        Ok(ds.object()?.get(tag).is_some())
    });
    // A value as text (multiple values separated by `\`); `()` if absent.
    engine.register_fn("get", |ds: &mut Dataset, tag: &str| -> ScriptResult<Dynamic> {
        let tag = parse_tag(tag)?;
        let Some(element) = ds.object()?.get(tag) else { return Ok(Dynamic::UNIT) };
        if element.vr() == VR::SQ {
            return Err(script_err(format!("{} is a sequence: use items()", tag_string(tag))));
        }
        if is_binary(element.vr()) {
            return Err(script_err(format!("{} holds binary data", tag_string(tag))));
        }
        let text = element.to_str().map_err(|e| script_err(e.to_string()))?;
        Ok(Dynamic::from(text.trim_matches(|c: char| c == '\0' || c == ' ').to_string()))
    });
    engine.register_fn("get_int", |ds: &mut Dataset, tag: &str| -> ScriptResult<Dynamic> {
        let tag = parse_tag(tag)?;
        Ok(match ds.object()?.get(tag) {
            None => Dynamic::UNIT,
            Some(e) => Dynamic::from(e.to_int::<i64>().map_err(|e| script_err(e.to_string()))?),
        })
    });
    engine.register_fn("get_float", |ds: &mut Dataset, tag: &str| -> ScriptResult<Dynamic> {
        let tag = parse_tag(tag)?;
        Ok(match ds.object()?.get(tag) {
            None => Dynamic::UNIT,
            Some(e) => Dynamic::from(e.to_float64().map_err(|e| script_err(e.to_string()))?),
        })
    });
    // Write a value; the VR is the element's if present, else the dictionary's.
    engine.register_fn("set", |ds: &mut Dataset, tag: &str, value: Dynamic| -> ScriptResult<()> {
        let tag = parse_tag(tag)?;
        let vr = match ds.object()?.get(tag) {
            Some(e) => e.vr(),
            None => StandardDataDictionary
                .by_tag(tag)
                .map(|e| e.vr().relaxed())
                .ok_or_else(|| script_err(format!("no VR known for {}: use set_vr()", tag_string(tag))))?,
        };
        let value = primitive(vr, &value)?;
        ds.object_mut()?.put(DataElement::new(tag, vr, value));
        Ok(())
    });
    engine.register_fn("set_vr", |ds: &mut Dataset, tag: &str, vr: &str, value: Dynamic| -> ScriptResult<()> {
        let tag = parse_tag(tag)?;
        let vr: VR = vr.parse().map_err(|_| script_err(format!("unknown VR {vr:?}")))?;
        let value = primitive(vr, &value)?;
        ds.object_mut()?.put(DataElement::new(tag, vr, value));
        Ok(())
    });
    engine.register_fn("remove", |ds: &mut Dataset, tag: &str| -> ScriptResult<bool> {
        let tag = parse_tag(tag)?;
        if ds.object()?.get(tag).is_none() {
            return Ok(false);
        }
        Ok(ds.object_mut()?.remove_element(tag))
    });
    engine.register_fn("remove_group", |ds: &mut Dataset, group: i64| -> ScriptResult<()> {
        ds.object_mut()?.retain(|e| i64::from(e.tag().group()) != group);
        Ok(())
    });
    // Copy an element from another dataset; false (and nothing changed) if
    // the other has none.
    engine.register_fn("copy_from", |ds: &mut Dataset, src: Dataset, tag: &str| -> ScriptResult<bool> {
        let tag = parse_tag(tag)?;
        let mut src = src;
        let Some(element) = src.object()?.get(tag).cloned() else { return Ok(false) };
        ds.object_mut()?.put(element);
        Ok(true)
    });
    engine.register_fn("copy_group", |ds: &mut Dataset, src: Dataset, group: i64| -> ScriptResult<()> {
        let mut src = src;
        let elements: Vec<_> = src.object()?.iter().filter(|e| i64::from(e.tag().group()) == group).cloned().collect();
        let obj = ds.object_mut()?;
        for element in elements {
            obj.put(element);
        }
        Ok(())
    });
    // The items of a sequence; empty if absent.
    engine.register_fn("items", |ds: &mut Dataset, tag: &str| -> ScriptResult<Array> {
        let tag = parse_tag(tag)?;
        let ts = ds.ts.clone();
        Ok(match ds.object()?.get(tag) {
            None => Array::new(),
            Some(e) => match e.items() {
                Some(items) => items_to_datasets(items, &ts),
                None => return Err(script_err(format!("{} is not a sequence", tag_string(tag)))),
            },
        })
    });
    engine.register_fn("set_items", |ds: &mut Dataset, tag: &str, items: Array| -> ScriptResult<()> {
        let tag = parse_tag(tag)?;
        let mut objects = Vec::with_capacity(items.len());
        for item in items {
            let mut item: Dataset = item
                .try_cast()
                .ok_or_else(|| script_err("set_items() takes an array of datasets"))?;
            objects.push(item.object()?.clone());
        }
        ds.object_mut()?.put(DataElement::new(tag, VR::SQ, DataSetSequence::new(objects, Length::UNDEFINED)));
        Ok(())
    });
    // Every top-level tag, as `"GGGGEEEE"`.
    engine.register_fn("tags", |ds: &mut Dataset| -> ScriptResult<Array> {
        Ok(ds.object()?.tags().map(|t| Dynamic::from(tag_string(t))).collect())
    });
    engine.register_fn("is_sequence", |ds: &mut Dataset, tag: &str| -> ScriptResult<bool> {
        let tag = parse_tag(tag)?;
        Ok(ds.object()?.get(tag).is_some_and(|e| matches!(e.value(), Value::Sequence(_))))
    });
    engine.register_fn("to_string", |ds: &mut Dataset| -> String {
        let class = ds.uid(tags::SOP_CLASS_UID).unwrap_or_default();
        let uid = ds.uid(tags::SOP_INSTANCE_UID).unwrap_or_default();
        format!("Dataset({class}, {uid})")
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> Engine {
        let mut engine = Engine::new();
        register(&mut engine);
        engine
    }

    fn received() -> InstanceData {
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.2")));
        obj.put(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3.4")));
        obj.put(DataElement::new(tags::SERIES_DESCRIPTION, VR::LO, PrimitiveValue::from("CHEST")));
        obj.put(DataElement::new(tags::ROWS, VR::US, PrimitiveValue::from(512u16)));
        let mut item = InMemDicomObject::new_empty();
        item.put(DataElement::new(tags::REFERENCED_SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("9.9")));
        obj.put(DataElement::new(tags::REFERENCED_SERIES_SEQUENCE, VR::SQ, DataSetSequence::new(vec![item], Length::UNDEFINED)));
        let bytes = crate::dimse::scp::pdu::encode_dataset(&obj, EXPLICIT_VR_LE).unwrap();
        InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.2".into(),
            sop_instance_uid: "1.2.3.4".into(),
            transfer_syntax: EXPLICIT_VR_LE.into(),
            payload: bytes.into(),
        }
    }

    fn run(script: &str) -> Dataset {
        let engine = engine();
        let mut scope = rhai::Scope::new();
        scope.push("ds", Dataset::from_instance(&received()));
        engine.run_with_scope(&mut scope, script).unwrap();
        scope.get_value::<Dataset>("ds").unwrap()
    }

    #[test]
    fn tags_are_read_by_keyword_or_number() {
        assert_eq!(parse_tag("SeriesDescription").unwrap(), tags::SERIES_DESCRIPTION);
        assert_eq!(parse_tag("(0008,103E)").unwrap(), tags::SERIES_DESCRIPTION);
        assert_eq!(parse_tag("0008103e").unwrap(), tags::SERIES_DESCRIPTION);
        assert!(parse_tag("NoSuchKeyword").is_err());
    }

    #[test]
    fn a_dataset_nobody_looks_into_stays_the_received_bytes() {
        let mut ds = run("let c = ds.sop_class; let u = ds.sop_instance_uid;");
        assert!(ds.untouched().is_some(), "UIDs come without decoding");
        let original = received();
        let out = encode(&mut ds).unwrap();
        assert_eq!(out.payload.bytes().unwrap(), original.payload.bytes().unwrap());
    }

    /// Plan 49: a script that edits an RLE instance re-encodes it in RLE with
    /// its pixel fragments as received.
    #[test]
    fn an_rle_instance_keeps_its_fragments_through_a_script() {
        use dicom_core::value::PixelFragmentSequence;
        const RLE: &str = "1.2.840.10008.1.2.5";
        const PIXEL_DATA: Tag = Tag(0x7FE0, 0x0010);

        let fragments = vec![vec![1u8, 2, 3, 4], vec![5u8, 6, 7, 8, 9, 10]];
        let mut obj = InMemDicomObject::new_empty();
        obj.put(DataElement::new(tags::SOP_CLASS_UID, VR::UI, PrimitiveValue::from("1.2.840.10008.5.1.4.1.1.66.4")));
        obj.put(DataElement::new(tags::SOP_INSTANCE_UID, VR::UI, PrimitiveValue::from("1.2.3.5")));
        obj.put(DataElement::new(
            PIXEL_DATA,
            VR::OB,
            Value::PixelSequence(PixelFragmentSequence::new(vec![0, 12], fragments.clone())),
        ));
        let instance = InstanceData {
            sop_class_uid: "1.2.840.10008.5.1.4.1.1.66.4".into(),
            sop_instance_uid: "1.2.3.5".into(),
            transfer_syntax: RLE.into(),
            payload: crate::dimse::scp::pdu::encode_dataset(&obj, RLE).unwrap().into(),
        };

        let engine = engine();
        let mut scope = rhai::Scope::new();
        scope.push("ds", Dataset::from_instance(&instance));
        engine.run_with_scope(&mut scope, r#"ds.set("SeriesDescription", "SEG [GW]");"#).unwrap();
        let mut ds = scope.get_value::<Dataset>("ds").unwrap();
        let out = encode(&mut ds).unwrap();

        assert_eq!(out.transfer_syntax, RLE);
        let back = decode_instance(&out).unwrap();
        assert_eq!(string_of(&back, tags::SERIES_DESCRIPTION).as_deref(), Some("SEG [GW]"));
        assert_eq!(back.get(PIXEL_DATA).unwrap().value().fragments().unwrap(), fragments.as_slice());
    }

    #[test]
    fn values_are_read_and_written_with_the_right_vr() {
        let mut ds = run(r#"
            ds.set("SeriesDescription", ds.get("SeriesDescription") + " [GW]");
            ds.set("Rows", ds.get_int("Rows") * 2);
            ds.set("ImageType", ["DERIVED", "SECONDARY"]);
            ds.set_vr("(0009,0010)", "LO", "PRIVATE CREATOR");
            if ds.get("StudyDescription") != () { throw "absent is ()"; }
        "#);
        let obj = ds.object().unwrap();
        assert_eq!(string_of(obj, tags::SERIES_DESCRIPTION).as_deref(), Some("CHEST [GW]"));
        assert_eq!(obj.get(tags::ROWS).unwrap().vr(), VR::US);
        assert_eq!(obj.get(tags::ROWS).unwrap().to_int::<u16>().unwrap(), 1024);
        assert_eq!(string_of(obj, tags::IMAGE_TYPE).as_deref(), Some("DERIVED\\SECONDARY"));
        assert_eq!(string_of(obj, Tag(0x0009, 0x0010)).as_deref(), Some("PRIVATE CREATOR"));
        assert!(ds.untouched().is_none());
    }

    #[test]
    fn sequences_are_read_and_rewritten_as_arrays_of_datasets() {
        let mut ds = run(r#"
            let items = ds.items("ReferencedSeriesSequence");
            items[0].set("ReferencedSOPInstanceUID", "8.8");
            let extra = new_dataset();
            extra.set("ReferencedSOPInstanceUID", "7.7");
            items.push(extra);
            ds.set_items("ReferencedSeriesSequence", items);
            if ds.items("OtherPatientIDsSequence").len() != 0 { throw "absent is empty"; }
        "#);
        let items = ds.object().unwrap().get(tags::REFERENCED_SERIES_SEQUENCE).unwrap().items().unwrap().to_vec();
        assert_eq!(items.len(), 2);
        assert_eq!(string_of(&items[0], tags::REFERENCED_SOP_INSTANCE_UID).as_deref(), Some("8.8"));
        assert_eq!(string_of(&items[1], tags::REFERENCED_SOP_INSTANCE_UID).as_deref(), Some("7.7"));
    }

    #[test]
    fn a_copy_is_independent_of_the_original() {
        let mut ds = run(r#"
            let copy = ds;
            copy.set("SeriesDescription", "COPY");
        "#);
        assert_eq!(string_of(ds.object().unwrap(), tags::SERIES_DESCRIPTION).as_deref(), Some("CHEST"));
    }

    #[test]
    fn script_errors_name_the_problem() {
        let engine = engine();
        let mut scope = rhai::Scope::new();
        scope.push("ds", Dataset::from_instance(&received()));
        for (script, expected) in [
            (r#"ds.get("ReferencedSeriesSequence")"#, "use items()"),
            (r#"ds.set("(0009,1001)", "x")"#, "use set_vr()"),
            (r#"ds.get("Nope")"#, "unknown tag"),
        ] {
            let err = engine.run_with_scope(&mut scope, script).unwrap_err().to_string();
            assert!(err.contains(expected), "{script}: {err}");
        }
    }
}
