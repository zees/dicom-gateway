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
use std::collections::HashMap;
use std::path::Path;

use dicom_core::{value::DataSetSequence, DataElement, Length, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;

use super::*;
use crate::dicomweb::part10_read::{encapsulated, read_metadata, tests::write_file};

const LE: &str = "1.2.840.10008.1.2.1";
const RLE: &str = "1.2.840.10008.1.2.5";
const JPEG_BASELINE: &str = "1.2.840.10008.1.2.4.50";
const LIMIT: u64 = 256 << 20;

/// A `rows`×`cols` image with every attribute the decoder requires.
fn image(sop: &str, rows: u16, cols: u16, frames: u32, bits: u16, photometric: &str, signed: bool) -> InMemDicomObject {
    let mut obj = crate::dicomweb::part10_read::tests::image(sop, frames);
    let samples: u16 = if matches!(photometric, "RGB" | "YBR_FULL" | "YBR_FULL_422") { 3 } else { 1 };
    for (tag, v) in [
        (ROWS, rows),
        (COLUMNS, cols),
        (BITS_ALLOCATED, bits),
        (Tag(0x0028, 0x0101), bits),
        (Tag(0x0028, 0x0102), bits - 1),
        (Tag(0x0028, 0x0103), u16::from(signed)),
        (SAMPLES_PER_PIXEL, samples),
        (PLANAR_CONFIGURATION, 0),
    ] {
        obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(v)));
    }
    obj.put(DataElement::new(PHOTOMETRIC, VR::CS, PrimitiveValue::from(photometric)));
    obj
}

fn ds(obj: &mut InMemDicomObject, tag: Tag, value: &str) {
    obj.put(DataElement::new(tag, VR::DS, PrimitiveValue::from(value)));
}

fn words(values: &[u16]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn meta_of(dir: &Path, obj: &InMemDicomObject, ts: &str) -> InstanceMeta {
    let sop = obj.element(Tag(0x0008, 0x0018)).unwrap().to_str().unwrap().to_string();
    read_metadata(&write_file(dir, &format!("{sop}.dcm"), obj, ts), "").unwrap()
}

fn png(meta: &InstanceMeta, req: RenderRequest) -> DynamicImage {
    let rendered = render(meta, &RenderRequest { format: ImageFormat::Png, ..req }, LIMIT).unwrap();
    assert_eq!(rendered.media_type, "image/png");
    image::load_from_memory(&rendered.bytes).unwrap()
}

fn luma(image: &DynamicImage) -> Vec<u8> {
    image.to_luma8().into_raw()
}

fn window(center: f64, width: f64) -> Option<Window> {
    Some(Window { center, width, function: VoiLutFunction::Linear })
}

/// A 2×2 signed CT: stored values for −1024, 40, 240 and 40 HU.
fn ct(sop: &str, photometric: &str) -> InMemDicomObject {
    let mut obj = image(sop, 2, 2, 1, 16, photometric, true);
    ds(&mut obj, RESCALE_INTERCEPT, "-1024");
    ds(&mut obj, RESCALE_SLOPE, "1");
    obj.put(DataElement::new(RESCALE_TYPE, VR::LO, PrimitiveValue::from("HU")));
    ds(&mut obj, WINDOW_CENTER, "40");
    ds(&mut obj, WINDOW_WIDTH, "400");
    obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(words(&[0, 1064, 1264, 1064]))));
    obj
}

#[test]
fn a_ct_is_rescaled_and_windowed() {
    let dir = tempfile::tempdir().unwrap();
    let meta = meta_of(dir.path(), &ct("1.1", "MONOCHROME2"), LE);
    let px = luma(&png(&meta, RenderRequest::default()));
    assert_eq!(px[0], 0, "−1024 HU is below the window");
    assert!((127..=129).contains(&px[1]), "40 HU is mid-grey, got {}", px[1]);
    assert_eq!(px[2], 255, "240 HU is above the window");

    // A requested window beats the stored one.
    let px = luma(&png(&meta, RenderRequest { window: window(1000.0, 10.0), ..Default::default() }));
    assert_eq!(px, [0, 0, 0, 0]);
    let px = luma(&png(&meta, RenderRequest { window: window(-1024.0, 10.0), ..Default::default() }));
    assert_eq!(px[1], 255);

    let info = info(&meta, LIMIT);
    assert_eq!(info.renderable, Ok(()));
    assert_eq!((info.rows, info.columns, info.frames), (2, 2, 1));
    assert_eq!(info.windows, [WindowInfo { center: 40.0, width: 400.0, explanation: None }]);
    assert_eq!(info.rescale, Some(RescaleInfo { slope: 1.0, intercept: -1024.0, kind: Some("HU".into()) }));
}

#[test]
fn monochrome1_is_inverted_and_no_window_normalises() {
    let dir = tempfile::tempdir().unwrap();
    let meta = meta_of(dir.path(), &ct("2.1", "MONOCHROME1"), LE);
    let px = luma(&png(&meta, RenderRequest::default()));
    assert_eq!((px[0], px[2]), (255, 0));

    let mut obj = ct("2.2", "MONOCHROME2");
    obj.remove_element(WINDOW_CENTER);
    obj.remove_element(WINDOW_WIDTH);
    let meta = meta_of(dir.path(), &obj, LE);
    let px = luma(&png(&meta, RenderRequest::default()));
    assert_eq!((px[0], px[2]), (0, 255), "min-max normalised: {px:?}");

    // Nothing to normalise: an empty frame is black, not white.
    let mut obj = image("2.3", 2, 2, 1, 8, "MONOCHROME2", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::from(vec![0u8; 4])));
    let meta = meta_of(dir.path(), &obj, LE);
    assert_eq!(luma(&png(&meta, RenderRequest::default())), [0; 4]);
}

#[test]
fn rgb_and_native_ybr_full_422_come_out_as_rgb() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("3.1", 2, 2, 1, 8, "RGB", false);
    let rgb: Vec<u8> = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 10, 20, 30];
    obj.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::from(rgb.clone())));
    let meta = meta_of(dir.path(), &obj, LE);
    assert_eq!(png(&meta, RenderRequest::default()).to_rgb8().into_raw(), rgb);

    // Two pixels per Y1 Y2 Cb Cr group; neutral chroma is grey.
    let mut obj = image("3.2", 2, 2, 1, 8, "YBR_FULL_422", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::from(vec![100u8, 200, 128, 128, 50, 60, 128, 128])));
    let meta = meta_of(dir.path(), &obj, LE);
    let out = png(&meta, RenderRequest::default()).to_rgb8();
    for (pixel, y) in out.pixels().zip([100u8, 200, 50, 60]) {
        for channel in pixel.0 {
            assert!(channel.abs_diff(y) <= 1, "{pixel:?} for Y {y}");
        }
    }
}

#[test]
fn a_jpeg_baseline_frame_decodes() {
    let dir = tempfile::tempdir().unwrap();
    let source: Vec<u8> = (0..64u32).map(|i| (i * 255 / 63) as u8).collect();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 100)
        .encode(&source, 8, 8, image::ExtendedColorType::L8)
        .unwrap();
    let mut obj = image("4.1", 8, 8, 1, 8, "MONOCHROME2", false);
    // Split over two fragments: a frame's fragments are joined.
    let half = jpeg.len() / 2;
    obj.put(encapsulated(vec![jpeg[..half].to_vec(), jpeg[half..].to_vec()], vec![]));
    let meta = meta_of(dir.path(), &obj, JPEG_BASELINE);
    let px = luma(&png(&meta, RenderRequest::default()));
    for (got, want) in px.iter().zip(&source) {
        assert!(got.abs_diff(*want) <= 8, "{got} for {want}");
    }
}

/// One frame of RLE: a single segment of literal bytes.
fn rle_frame(pixels: &[u8]) -> Vec<u8> {
    let mut header = vec![0u8; 64];
    header[..4].copy_from_slice(&1u32.to_le_bytes());
    header[4..8].copy_from_slice(&64u32.to_le_bytes());
    header.push((pixels.len() - 1) as u8);
    header.extend_from_slice(pixels);
    if header.len() % 2 == 1 {
        header.push(0);
    }
    header
}

#[test]
fn frame_three_of_five_is_frame_three() {
    let dir = tempfile::tempdir().unwrap();

    // Native: frame f holds f × 1000 everywhere.
    let mut obj = image("5.1", 2, 2, 5, 16, "MONOCHROME2", false);
    let pixels: Vec<u16> = (1..=5u16).flat_map(|f| [f * 1000; 4]).collect();
    obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(words(&pixels))));
    let meta = meta_of(dir.path(), &obj, LE);
    let at = |frame| luma(&png(&meta, RenderRequest { frame, window: window(3000.0, 1000.0), ..Default::default() }))[0];
    assert!((127..=129).contains(&at(3)), "frame 3: {}", at(3));
    assert_eq!((at(2), at(4)), (0, 255));
    assert!(matches!(render(&meta, &RenderRequest { frame: 6, ..Default::default() }, LIMIT), Err(RenderError::NotFound(_))));

    // Encapsulated (RLE): frame f holds f × 40.
    let mut obj = image("5.2", 2, 2, 5, 8, "MONOCHROME2", false);
    obj.put(encapsulated((1..=5u8).map(|f| rle_frame(&[f * 40; 4])).collect(), vec![]));
    let meta = meta_of(dir.path(), &obj, RLE);
    let at = |frame| luma(&png(&meta, RenderRequest { frame, window: window(120.0, 80.0), ..Default::default() }))[0];
    assert!((127..=129).contains(&at(3)), "frame 3: {}", at(3));
    assert_eq!((at(1), at(5)), (0, 255));
    assert!(matches!(render(&meta, &RenderRequest { frame: 6, ..Default::default() }, LIMIT), Err(RenderError::NotFound(_))));
}

/// Plan 49: a binary SEG frame in RLE — one segment, bit-packed — renders
/// instead of failing as a bad RLE frame.
#[test]
fn a_one_bit_rle_segmentation_frame_renders() {
    let dir = tempfile::tempdir().unwrap();
    // 3 × 5 = 15 pixels; frame 2 starts mid-byte in native packing.
    let (rows, cols) = (3u16, 5u16);
    let pixels = (rows * cols) as usize;
    let mask = |f: usize, i: usize| (i + f).is_multiple_of(3);
    let mut native = vec![0u8; (2 * pixels).div_ceil(8)];
    for f in 0..2 {
        for i in 0..pixels {
            if mask(f, i) {
                native[(f * pixels + i) / 8] |= 1 << ((f * pixels + i) % 8);
            }
        }
    }
    let geometry = rle::Geometry { pixels, samples: 1, bits_allocated: 1 };
    let fragments = rle::encode_frames(&native, 2, geometry).unwrap();
    let mut obj = image("5.3", rows, cols, 2, 1, "MONOCHROME2", false);
    obj.put(encapsulated(fragments, vec![]));
    let meta = meta_of(dir.path(), &obj, RLE);
    for frame in 1..=2u32 {
        let px = luma(&png(&meta, RenderRequest { frame, ..Default::default() }));
        let want: Vec<u8> = (0..pixels).map(|i| if mask(frame as usize - 1, i) { 255 } else { 0 }).collect();
        assert_eq!(px, want, "frame {frame}");
    }
}

#[test]
fn per_frame_functional_groups_follow_the_frame() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("5.3", 2, 2, 2, 16, "MONOCHROME2", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(words(&[100; 8]))));
    // Frame 2 is rescaled ×10, so 100 lands at 1000, the window's top.
    let group = |slope: &str| {
        let mut transform = InMemDicomObject::new_empty();
        ds(&mut transform, RESCALE_SLOPE, slope);
        ds(&mut transform, RESCALE_INTERCEPT, "0");
        let mut item = InMemDicomObject::new_empty();
        item.put(DataElement::new(PIXEL_VALUE_TRANSFORMATION, VR::SQ, DataSetSequence::new(vec![transform], Length::UNDEFINED)));
        item
    };
    obj.put(DataElement::new(PER_FRAME_FUNCTIONAL_GROUPS, VR::SQ, DataSetSequence::new(vec![group("1"), group("10")], Length::UNDEFINED)));
    let meta = meta_of(dir.path(), &obj, LE);
    let at = |frame| luma(&png(&meta, RenderRequest { frame, window: window(500.0, 800.0), ..Default::default() }))[0];
    assert!(at(1) < 40, "frame 1: {}", at(1));
    assert_eq!(at(2), 255);
}

#[test]
fn a_voi_lut_stored_as_bulk_data_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("6.1", 2, 2, 1, 16, "MONOCHROME2", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(words(&[0, 1023, 512, 0]))));
    // 1024 entries, inverting: 2048 bytes, so read as bulk data.
    let lut: Vec<u16> = (0..1024u16).map(|i| 255 - i / 4).collect();
    let mut item = InMemDicomObject::new_empty();
    item.put(DataElement::new(Tag(0x0028, 0x3002), VR::US, PrimitiveValue::U16([1024u16, 0, 8].iter().copied().collect())));
    item.put(DataElement::new(LUT_DATA, VR::OW, PrimitiveValue::from(words(&lut))));
    obj.put(DataElement::new(Tag(0x0028, 0x3010), VR::SQ, DataSetSequence::new(vec![item], Length::UNDEFINED)));
    let meta = meta_of(dir.path(), &obj, LE);
    assert!(meta.bulk.contains(&TagPath::parse("00283010/0/00283006").unwrap()));
    let px = luma(&png(&meta, RenderRequest::default()));
    assert!(px[0] > 250 && px[1] < 5, "inverted by the LUT: {px:?}");
}

#[test]
fn palette_colour_is_looked_up() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("7.1", 2, 2, 1, 8, "PALETTE COLOR", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::from(vec![0u8, 1, 2, 3])));
    let channel = |f: fn(u16) -> u16| words(&(0..256u16).map(|i| f(i.min(5)) << 8).collect::<Vec<_>>());
    for (i, data) in [channel(|i| i * 50), channel(|i| 255 - i * 50), channel(|_| 7)].into_iter().enumerate() {
        let n = i as u16;
        obj.put(DataElement::new(Tag(0x0028, 0x1101 + n), VR::US, PrimitiveValue::U16([256u16, 0, 16].iter().copied().collect())));
        obj.put(DataElement::new(Tag(0x0028, 0x1201 + n), VR::OW, PrimitiveValue::from(data)));
    }
    let meta = meta_of(dir.path(), &obj, LE);
    let out = png(&meta, RenderRequest::default()).to_rgb8();
    assert_eq!(out.get_pixel(0, 0).0, [0, 255, 7]);
    assert_eq!(out.get_pixel(1, 1).0, [150, 105, 7]);
}

#[test]
fn a_32_bit_dose_grid_is_normalised() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("8.1", 2, 2, 1, 32, "MONOCHROME2", false);
    ds(&mut obj, Tag(0x3004, 0x000E), "0.001");
    let values: Vec<u8> = [0u32, 500, 1000, 1000].iter().flat_map(|v| v.to_le_bytes()).collect();
    obj.put(DataElement::new(PIXEL_DATA, VR::OW, PrimitiveValue::from(values)));
    let meta = meta_of(dir.path(), &obj, LE);
    let px = luma(&png(&meta, RenderRequest::default()));
    assert_eq!(px[0], 0);
    assert!((127..=129).contains(&px[1]));
    assert_eq!(px[3], 255);
}

#[test]
fn an_over_limit_frame_is_refused_before_it_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let meta = meta_of(dir.path(), &ct("9.1", "MONOCHROME2"), LE);
    let err = render(&meta, &RenderRequest::default(), 7).err().unwrap();
    assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(info(&meta, 7).renderable.unwrap_err().contains("max_decoded_bytes"));
}

#[test]
fn an_object_without_pixel_data_is_not_renderable() {
    let dir = tempfile::tempdir().unwrap();
    let obj = crate::dicomweb::part10_read::tests::image("10.1", 1);
    let meta = meta_of(dir.path(), &obj, LE);
    assert!(info(&meta, LIMIT).renderable.unwrap_err().contains("no pixel data"));
    assert!(matches!(render(&meta, &RenderRequest::default(), LIMIT), Err(RenderError::NotFound(_))));
}

#[test]
fn a_missing_codec_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("11.1", 2, 2, 1, 8, "MONOCHROME2", false);
    obj.put(encapsulated(vec![vec![0, 0]], vec![]));
    let meta = meta_of(dir.path(), &obj, "1.2.840.10008.1.2.4.80");
    let err = render(&meta, &RenderRequest::default(), LIMIT).err().unwrap();
    assert_eq!(err.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(err.message().contains("JPEG-LS"), "{err}");
}

#[test]
fn jpeg_and_viewport() {
    let dir = tempfile::tempdir().unwrap();
    let mut obj = image("12.1", 40, 20, 1, 8, "MONOCHROME2", false);
    obj.put(DataElement::new(PIXEL_DATA, VR::OB, PrimitiveValue::from((0..800u32).map(|i| i as u8).collect::<Vec<_>>())));
    let meta = meta_of(dir.path(), &obj, LE);
    let rendered = render(&meta, &RenderRequest { viewport: Some((10, 10)), ..Default::default() }, LIMIT).unwrap();
    assert_eq!(rendered.media_type, "image/jpeg");
    let img = image::load_from_memory(&rendered.bytes).unwrap();
    assert_eq!((img.width(), img.height()), (5, 10), "fits inside, keeps the aspect ratio");
    // Never upscaled.
    let img = png(&meta, RenderRequest { viewport: Some((400, 400)), ..Default::default() });
    assert_eq!((img.width(), img.height()), (20, 40));
}

#[test]
fn parameters_parse_in_ps3_18_syntax() {
    let q = |pairs: &[(&str, &str)]| {
        parse_query(&pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<HashMap<_, _>>())
    };
    let req = q(&[("frame", "3"), ("window", "40,400,sigmoid"), ("viewport", "512,256"), ("quality", "75")]).unwrap();
    assert_eq!(req.frame, 3);
    assert_eq!(req.window, Some(Window { center: 40.0, width: 400.0, function: VoiLutFunction::Sigmoid }));
    assert_eq!(req.viewport, Some((512, 256)));
    assert_eq!(req.format, ImageFormat::Jpeg { quality: 75 });
    assert_eq!(q(&[("format", "png"), ("annotation", "patient")]).unwrap().format, ImageFormat::Png);
    assert_eq!(q(&[]).unwrap(), RenderRequest::default());

    for bad in [
        &[("window", "abc")][..],
        &[("window", "40,0")],
        &[("window", "40,400,cubic")],
        &[("frame", "0")],
        &[("viewport", "10")],
        &[("viewport", "0,10")],
        &[("quality", "101")],
        &[("format", "gif")],
    ] {
        assert!(matches!(q(bad), Err(RenderError::BadRequest(_))), "{bad:?}");
    }
}

#[test]
fn the_linear_window_follows_ps3_3() {
    let w = Window { center: 40.0, width: 400.0, function: VoiLutFunction::Linear };
    assert_eq!(convert::apply_window(-160.0, w), 0);
    assert_eq!(convert::apply_window(240.0, w), 255);
    assert!((127..=129).contains(&convert::apply_window(40.0, w)));
}

/// JPEG 2000 and other sample files too big to commit:
/// `RENDER_SAMPLES=/path/a.dcm:/path/b.dcm cargo test -- --ignored samples`;
/// with `RENDER_OUT=<dir>` the images are written there to look at, and
/// with `RENDER_MIDDLE=1` each instance's middle frame is rendered.
#[test]
#[ignore]
fn samples_from_the_environment_render() {
    let Ok(paths) = std::env::var("RENDER_SAMPLES") else { return };
    let out = std::env::var_os("RENDER_OUT").map(std::path::PathBuf::from);
    let mut failed = 0;
    for (i, path) in std::env::split_paths(&paths).enumerate() {
        // Legacy archive files without a File Meta group are implicit VR.
        let meta = read_metadata(&path, "1.2.840.10008.1.2").unwrap();
        let started = std::time::Instant::now();
        let frame = if std::env::var_os("RENDER_MIDDLE").is_some() { meta.number_of_frames() / 2 + 1 } else { 1 };
        let rendered = render(&meta, &RenderRequest { frame, ..Default::default() }, LIMIT);
        println!("{}: {:?} in {:?}", path.display(), rendered.as_ref().map(|r| r.bytes.len()), started.elapsed());
        match (&rendered, &out) {
            (Ok(r), Some(dir)) => std::fs::write(dir.join(format!("{i:02}.jpg")), &r.bytes).unwrap(),
            (Err(_), _) => failed += 1,
            _ => {}
        }
    }
    assert_eq!(failed, 0);
}

