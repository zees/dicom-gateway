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
//! Rendered images (plan 36): one frame of an instance's pixel data, decoded,
//! put through the Modality LUT and a window, and encoded as an 8-bit JPEG or
//! PNG — DICOMweb's rendered resource (PS3.18 §9.5).
//!
//! Works from an [`InstanceMeta`], so only the requested frame is read: a
//! small object is built from the metadata with that frame as its only pixel
//! data, and decoded by `dicom-pixeldata`. The whole instance is never opened.
//!
//! Not rendered (Decision 8): Presentation States, overlays, ICC profiles,
//! `annotation=`.

mod convert;
mod params;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::http::StatusCode;
use dicom_core::{
    value::PixelFragmentSequence, DataElement, DicomValue, PrimitiveValue, Tag, VR,
};
use dicom_object::{meta::FileMetaTableBuilder, FileDicomObject, InMemDicomObject};
use dicom_pixeldata::{PixelDecoder, VoiLutFunction};
use dicom_transfer_syntax_registry::{TransferSyntaxIndex, TransferSyntaxRegistry};
use image::DynamicImage;
use serde::Serialize;
use tokio::sync::Semaphore;

use crate::codec::rle;
use crate::config::RenderConfig;
use crate::dicomweb::json::{TagPath, DOUBLE_FLOAT_PIXEL_DATA, FLOAT_PIXEL_DATA, PIXEL_DATA};
use crate::dicomweb::part10_read::{BulkLocation, InstanceMeta};
use crate::error::GatewayError;

pub use params::parse_query;

const NUMBER_OF_FRAMES: Tag = Tag(0x0028, 0x0008);
const SAMPLES_PER_PIXEL: Tag = Tag(0x0028, 0x0002);
const PHOTOMETRIC: Tag = Tag(0x0028, 0x0004);
const PLANAR_CONFIGURATION: Tag = Tag(0x0028, 0x0006);
const ROWS: Tag = Tag(0x0028, 0x0010);
const COLUMNS: Tag = Tag(0x0028, 0x0011);
const BITS_ALLOCATED: Tag = Tag(0x0028, 0x0100);
const BITS_STORED: Tag = Tag(0x0028, 0x0101);
const HIGH_BIT: Tag = Tag(0x0028, 0x0102);
const WINDOW_CENTER: Tag = Tag(0x0028, 0x1050);
const WINDOW_WIDTH: Tag = Tag(0x0028, 0x1051);
const WINDOW_EXPLANATION: Tag = Tag(0x0028, 0x1055);
const RESCALE_INTERCEPT: Tag = Tag(0x0028, 0x1052);
const RESCALE_SLOPE: Tag = Tag(0x0028, 0x1053);
const RESCALE_TYPE: Tag = Tag(0x0028, 0x1054);
const SHARED_FUNCTIONAL_GROUPS: Tag = Tag(0x5200, 0x9229);
const PER_FRAME_FUNCTIONAL_GROUPS: Tag = Tag(0x5200, 0x9230);
const FRAME_VOI_LUT: Tag = Tag(0x0028, 0x9132);
const PIXEL_VALUE_TRANSFORMATION: Tag = Tag(0x0028, 0x9145);
const EXTENDED_OFFSET_TABLE: Tag = Tag(0x7FE0, 0x0001);
const EXTENDED_OFFSET_TABLE_LENGTHS: Tag = Tag(0x7FE0, 0x0002);
/// LUT Data of a VOI or Modality LUT Sequence item.
const LUT_DATA: Tag = Tag(0x0028, 0x3006);
/// Red, Green and Blue Palette Color LUT Data.
const PALETTE_DATA: [Tag; 3] = [Tag(0x0028, 0x1201), Tag(0x0028, 0x1202), Tag(0x0028, 0x1203)];
/// Segmented Red, Green and Blue Palette Color LUT Data.
const SEGMENTED_PALETTE_DATA: [Tag; 3] = [Tag(0x0028, 0x1221), Tag(0x0028, 0x1222), Tag(0x0028, 0x1223)];

const EXPLICIT_VR_LE: &str = "1.2.840.10008.1.2.1";

/// What `/rendered` answers while the switch is off (Decision 10).
pub const SWITCHED_OFF: &str = "image rendering is switched off ([render] enabled)";

/// JPEG quality when the request names none.
pub const DEFAULT_QUALITY: u8 = 90;

// ── Requests and answers ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageFormat {
    Jpeg { quality: u8 },
    Png,
}

impl ImageFormat {
    pub fn media_type(self) -> &'static str {
        match self {
            ImageFormat::Jpeg { .. } => "image/jpeg",
            ImageFormat::Png => "image/png",
        }
    }
}

/// A window to apply instead of the object's own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub center: f64,
    pub width: f64,
    pub function: VoiLutFunction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderRequest {
    /// 1-based, as in DICOMweb.
    pub frame: u32,
    pub window: Option<Window>,
    /// Fit inside, keep the aspect ratio, never upscale.
    pub viewport: Option<(u32, u32)>,
    pub format: ImageFormat,
}

impl Default for RenderRequest {
    fn default() -> Self {
        Self { frame: 1, window: None, viewport: None, format: ImageFormat::Jpeg { quality: DEFAULT_QUALITY } }
    }
}

impl RenderRequest {
    /// Every parameter that changes the image, for an `ETag`.
    pub fn cache_key(&self) -> String {
        let window = self.window.map_or(String::new(), |w| format!("{},{},{:?}", w.center, w.width, w.function));
        let viewport = self.viewport.map_or(String::new(), |(w, h)| format!("{w}x{h}"));
        format!("{}|{window}|{viewport}|{:?}", self.frame, self.format)
    }
}

/// An encoded image.
pub struct Rendered {
    pub bytes: Vec<u8>,
    pub media_type: &'static str,
}

/// Why a frame was not rendered, as an HTTP status would say it.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderError {
    /// A parameter that does not parse.
    BadRequest(String),
    /// No such instance or frame, or no pixel data.
    NotFound(String),
    /// The decoded frame would exceed `max_decoded_bytes`.
    TooBig(String),
    /// No decoder for the transfer syntax, or an image kind not rendered.
    Unsupported(String),
    /// Decoding or encoding failed.
    Failed(String),
}

impl RenderError {
    pub fn status(&self) -> StatusCode {
        match self {
            RenderError::BadRequest(_) => StatusCode::BAD_REQUEST,
            RenderError::NotFound(_) => StatusCode::NOT_FOUND,
            RenderError::TooBig(_) => StatusCode::PAYLOAD_TOO_LARGE,
            RenderError::Unsupported(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            RenderError::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            RenderError::BadRequest(m)
            | RenderError::NotFound(m)
            | RenderError::TooBig(m)
            | RenderError::Unsupported(m)
            | RenderError::Failed(m) => m,
        }
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

/// What a page needs to know before asking for images; serialised as JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageInfo {
    pub frames: u32,
    pub rows: u16,
    pub columns: u16,
    pub photometric: String,
    pub transfer_syntax: String,
    pub windows: Vec<WindowInfo>,
    pub rescale: Option<RescaleInfo>,
    /// Why not: no pixel data, codec missing, too big, switched off.
    pub renderable: Result<(), String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WindowInfo {
    pub center: f64,
    pub width: f64,
    pub explanation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RescaleInfo {
    pub slope: f64,
    pub intercept: f64,
    /// Rescale Type, e.g. `HU`.
    pub kind: Option<String>,
}

impl Serialize for ImageInfo {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("ImageInfo", 9)?;
        s.serialize_field("frames", &self.frames)?;
        s.serialize_field("rows", &self.rows)?;
        s.serialize_field("columns", &self.columns)?;
        s.serialize_field("photometric", &self.photometric)?;
        s.serialize_field("transfer_syntax", &self.transfer_syntax)?;
        s.serialize_field("windows", &self.windows)?;
        s.serialize_field("rescale", &self.rescale)?;
        s.serialize_field("renderable", &self.renderable.is_ok())?;
        s.serialize_field("reason", &self.renderable.as_ref().err())?;
        s.end()
    }
}

// ── The renderer: switch and limits ──────────────────────────────────────────

/// The switch, the size limit and the concurrency limit (Decisions 6, 10).
pub struct Renderer {
    enabled: bool,
    max_decoded_bytes: u64,
    /// At most one render per core; the rest wait.
    permits: Arc<Semaphore>,
}

impl Renderer {
    pub fn new(config: &RenderConfig) -> Self {
        let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
        Self {
            enabled: config.enabled,
            max_decoded_bytes: config.max_decoded_bytes,
            permits: Arc::new(Semaphore::new(cores)),
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn max_decoded_bytes(&self) -> u64 {
        self.max_decoded_bytes
    }

    /// Run `work` on the blocking pool once a render slot is free.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, RenderError> + Send + 'static,
    ) -> Result<T, RenderError> {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| RenderError::Failed("the renderer is shutting down".into()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|e| RenderError::Failed(format!("render task failed: {e}")))?
    }
}

// ── Info ─────────────────────────────────────────────────────────────────────

/// The image attributes a page shows, and whether frames can be rendered.
pub fn info(meta: &InstanceMeta, max_decoded_bytes: u64) -> ImageInfo {
    let obj = &meta.dataset;
    let shared = first_item(obj, SHARED_FUNCTIONAL_GROUPS);

    let window_source = if obj.element(WINDOW_CENTER).is_ok() {
        Some(obj)
    } else {
        shared.and_then(|s| first_item(s, FRAME_VOI_LUT))
    };
    let windows = window_source.map_or_else(Vec::new, |src| {
        let centers = floats(src, WINDOW_CENTER);
        let widths = floats(src, WINDOW_WIDTH);
        let explanations = strings(src, WINDOW_EXPLANATION);
        centers
            .iter()
            .zip(&widths)
            .enumerate()
            .map(|(i, (&center, &width))| WindowInfo { center, width, explanation: explanations.get(i).cloned() })
            .collect()
    });

    let rescale_source = if obj.element(RESCALE_SLOPE).is_ok() || obj.element(RESCALE_INTERCEPT).is_ok() {
        Some(obj)
    } else {
        shared.and_then(|s| first_item(s, PIXEL_VALUE_TRANSFORMATION))
    };
    let rescale = rescale_source.and_then(|src| {
        let slope = floats(src, RESCALE_SLOPE).first().copied();
        let intercept = floats(src, RESCALE_INTERCEPT).first().copied();
        (slope.is_some() || intercept.is_some()).then(|| RescaleInfo {
            slope: slope.unwrap_or(1.0),
            intercept: intercept.unwrap_or(0.0),
            kind: strings(src, RESCALE_TYPE).into_iter().next(),
        })
    });

    ImageInfo {
        frames: meta.number_of_frames(),
        rows: int(obj, ROWS).unwrap_or(0) as u16,
        columns: int(obj, COLUMNS).unwrap_or(0) as u16,
        photometric: strings(obj, PHOTOMETRIC).into_iter().next().unwrap_or_default(),
        transfer_syntax: meta.transfer_syntax.clone(),
        windows,
        rescale,
        renderable: check(meta, max_decoded_bytes).map(|_| ()).map_err(|e| e.message().to_string()),
    }
}

// ── Render ───────────────────────────────────────────────────────────────────

/// What [`check`] learned about the image.
struct Geometry {
    rows: u64,
    columns: u64,
    samples: u64,
    bits_allocated: u64,
    photometric: String,
    encapsulated: bool,
}

/// Whether frames of this instance can be rendered at all, before anything
/// is read: pixel data present, a decoder for it, a kind of image rendered
/// here, and a decoded frame within the limit.
fn check(meta: &InstanceMeta, max_decoded_bytes: u64) -> Result<Geometry, RenderError> {
    if [FLOAT_PIXEL_DATA, DOUBLE_FLOAT_PIXEL_DATA]
        .iter()
        .any(|&tag| meta.locations.contains_key(&TagPath::top(tag)))
    {
        return Err(RenderError::Unsupported("float pixel data is not rendered".into()));
    }
    let encapsulated = match meta.locations.get(&TagPath::top(PIXEL_DATA)) {
        Some(BulkLocation::Native { .. } | BulkLocation::Memory(_)) => false,
        Some(BulkLocation::Encapsulated { .. } | BulkLocation::MemoryFragments { .. }) => true,
        None => return Err(RenderError::NotFound("the instance has no pixel data".into())),
    };

    let obj = &meta.dataset;
    let need = |tag: Tag, name: &str| {
        int(obj, tag).ok_or_else(|| RenderError::Unsupported(format!("{name} is missing")))
    };
    let rows = need(ROWS, "Rows")?;
    let columns = need(COLUMNS, "Columns")?;
    let bits_allocated = need(BITS_ALLOCATED, "Bits Allocated")?;
    let samples = int(obj, SAMPLES_PER_PIXEL).unwrap_or(1);
    let photometric = strings(obj, PHOTOMETRIC).into_iter().next().unwrap_or_default();

    let ts_uid = meta.transfer_syntax.trim_end_matches('\0');
    let ts = TransferSyntaxRegistry
        .get(ts_uid)
        .ok_or_else(|| RenderError::Unsupported(format!("unknown transfer syntax {ts_uid}")))?;
    if !ts.can_decode_all() {
        return Err(RenderError::Unsupported(format!(
            "cannot decode {} ({ts_uid}): {}",
            ts.name(),
            missing_codec(ts_uid)
        )));
    }

    match (samples, bits_allocated) {
        (1, 1 | 8 | 16 | 32) | (3, 8 | 16) => {}
        _ => {
            return Err(RenderError::Unsupported(format!(
                "{samples} sample(s) of {bits_allocated} bits are not rendered"
            )))
        }
    }
    let supported = match samples {
        1 => matches!(photometric.as_str(), "MONOCHROME1" | "MONOCHROME2" | "PALETTE COLOR"),
        // A decoder hands back RGB whatever the stored colour space.
        _ if encapsulated => true,
        _ => matches!(photometric.as_str(), "RGB" | "YBR_FULL" | "YBR_FULL_422"),
    };
    if !supported {
        return Err(RenderError::Unsupported(format!(
            "Photometric Interpretation {photometric:?} with {samples} sample(s) is not rendered"
        )));
    }
    if photometric == "PALETTE COLOR"
        && SEGMENTED_PALETTE_DATA.iter().any(|&tag| has_element(meta, TagPath::top(tag)))
    {
        return Err(RenderError::Unsupported("segmented palette colour LUTs are not rendered".into()));
    }

    let decoded = rows * columns * samples * bits_allocated.max(8) / 8;
    if decoded > max_decoded_bytes {
        return Err(RenderError::TooBig(format!(
            "a decoded frame is {} MiB ({rows} × {columns} × {samples} × {bits_allocated} bits), \
             over the {} MiB limit ([render] max_decoded_bytes)",
            decoded >> 20,
            max_decoded_bytes >> 20
        )));
    }
    Ok(Geometry { rows, columns, samples, bits_allocated, photometric, encapsulated })
}

/// Why a transfer syntax the registry knows has no decoder in this build.
fn missing_codec(ts_uid: &str) -> &'static str {
    match ts_uid {
        "1.2.840.10008.1.2.4.80" | "1.2.840.10008.1.2.4.81" => "the gateway is built without JPEG-LS",
        "1.2.840.10008.1.2.4.100"
        | "1.2.840.10008.1.2.4.101"
        | "1.2.840.10008.1.2.4.102"
        | "1.2.840.10008.1.2.4.103"
        | "1.2.840.10008.1.2.4.104"
        | "1.2.840.10008.1.2.4.105"
        | "1.2.840.10008.1.2.4.106"
        | "1.2.840.10008.1.2.4.107"
        | "1.2.840.10008.1.2.4.108" => "video is not rendered",
        _ => "no decoder for it in this build",
    }
}

/// Render one frame of `meta`.
pub fn render(meta: &InstanceMeta, req: &RenderRequest, max_decoded_bytes: u64) -> Result<Rendered, RenderError> {
    let mut geometry = check(meta, max_decoded_bytes)?;
    let count = meta.number_of_frames();
    if req.frame == 0 || req.frame > count {
        return Err(RenderError::NotFound(format!("frame {} does not exist; the instance has {count}", req.frame)));
    }

    let mut pixels = frame_bytes(meta, req.frame, geometry.encapsulated)?;
    if meta.transfer_syntax.trim_end_matches('\0') == rle::RLE_LOSSLESS {
        let frame = rle::Geometry {
            pixels: (geometry.rows * geometry.columns) as usize,
            samples: geometry.samples as usize,
            bits_allocated: geometry.bits_allocated as u16,
        };
        pixels = rle::decode(&pixels, frame).map_err(|e| RenderError::Failed(format!("bad RLE frame: {e}")))?;
        geometry.encapsulated = false;
    }
    if geometry.bits_allocated == 1 && !geometry.encapsulated {
        // dicom-pixeldata cannot convert 1-bit frames: one 0/1 byte a pixel.
        pixels = unpack_bits(&pixels, (geometry.rows * geometry.columns) as usize);
        geometry.bits_allocated = 8;
    }
    let obj = single_frame_object(meta, req.frame, pixels, &geometry)?;
    let decoded = obj.decode_pixel_data_frame(0).map_err(|e| {
        RenderError::Failed(format!("cannot decode frame {} ({}): {e}", req.frame, meta.transfer_syntax))
    })?;
    let mut image = convert::to_image(&decoded, &obj, req.window)?;

    if let Some((w, h)) = req.viewport
        && (image.width() > w || image.height() > h)
    {
        image = image.resize(w, h, image::imageops::FilterType::Triangle);
    }
    encode(&image, req.format)
}

/// `count` bit-packed pixels (first pixel in the least significant bit), one
/// byte each.
fn unpack_bits(packed: &[u8], count: usize) -> Vec<u8> {
    (0..count).map(|i| packed.get(i / 8).map_or(0, |b| b >> (i % 8) & 1)).collect()
}

/// The stored bytes of one frame, its fragments joined.
fn frame_bytes(meta: &InstanceMeta, frame: u32, encapsulated: bool) -> Result<Vec<u8>, RenderError> {
    let value = if !encapsulated && meta.number_of_frames() == 1 {
        // The whole value is the frame. Read as such, native YBR_FULL_422 —
        // two bytes a pixel, not three — is not refused as too short.
        meta.read_bulk(&TagPath::top(PIXEL_DATA))
    } else {
        meta.read_frames(&[frame])
    }
    .map_err(read_error)?;
    let mut out = Vec::with_capacity(value.len() as usize);
    for payload in value.parts.iter().flatten() {
        let bytes = payload.bytes().map_err(|e| RenderError::Failed(format!("cannot read the frame: {e}")))?;
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

fn read_error(e: anyhow::Error) -> RenderError {
    match e.downcast_ref::<GatewayError>() {
        Some(GatewayError::NotFound(m)) => RenderError::NotFound(m.clone()),
        _ => RenderError::Failed(format!("{e:#}")),
    }
}

/// `meta`'s attributes with `pixels` as its only frame, in a form the decoder
/// takes: a Part-10 object with one frame.
fn single_frame_object(
    meta: &InstanceMeta,
    frame: u32,
    mut pixels: Vec<u8>,
    geometry: &Geometry,
) -> Result<FileDicomObject<InMemDicomObject>, RenderError> {
    let mut obj = meta.dataset.clone();
    // Paths name the original items, so before the functional groups shrink.
    restore_luts(meta, &mut obj)?;
    keep_frame_group(&mut obj, frame);

    obj.put(DataElement::new(NUMBER_OF_FRAMES, VR::IS, PrimitiveValue::from("1")));
    obj.remove_element(EXTENDED_OFFSET_TABLE);
    obj.remove_element(EXTENDED_OFFSET_TABLE_LENGTHS);

    let ts = if geometry.encapsulated {
        let fragments = vec![pixels];
        obj.put(DataElement::new(
            PIXEL_DATA,
            VR::OB,
            DicomValue::PixelSequence(PixelFragmentSequence::new(vec![], fragments)),
        ));
        meta.transfer_syntax.trim_end_matches('\0').to_string()
    } else {
        // The bytes are little endian as read, whatever the file's syntax:
        // big endian and deflated files were decoded into memory.
        if geometry.photometric == "YBR_FULL_422"
            && geometry.bits_allocated == 8
            && pixels.len() as u64 == geometry.rows * geometry.columns * 2
        {
            pixels = convert::expand_ybr_422(&pixels);
            obj.put(DataElement::new(PHOTOMETRIC, VR::CS, PrimitiveValue::from("YBR_FULL")));
            obj.put(DataElement::new(PLANAR_CONFIGURATION, VR::US, PrimitiveValue::from(0u16)));
        }
        let expected = (geometry.rows * geometry.columns * geometry.samples * geometry.bits_allocated).div_ceil(8);
        if (pixels.len() as u64) < expected {
            return Err(RenderError::Failed(format!(
                "the frame is {} bytes, short of the {expected} its attributes call for",
                pixels.len()
            )));
        }
        if geometry.bits_allocated == 8 && int(&obj, BITS_ALLOCATED) == Some(1) {
            // Unpacked from 1 bit by `render`.
            for (tag, value) in [(BITS_ALLOCATED, 8u16), (BITS_STORED, 8), (HIGH_BIT, 7)] {
                obj.put(DataElement::new(tag, VR::US, PrimitiveValue::from(value)));
            }
        }
        let vr = if geometry.bits_allocated > 8 { VR::OW } else { VR::OB };
        obj.put(DataElement::new(PIXEL_DATA, vr, PrimitiveValue::from(pixels)));
        EXPLICIT_VR_LE.to_string()
    };

    obj.with_meta(
        FileMetaTableBuilder::new()
            .transfer_syntax(ts)
            .media_storage_sop_class_uid("1.2")
            .media_storage_sop_instance_uid("1.2"),
    )
    .map_err(|e| RenderError::Failed(format!("cannot prepare the frame for decoding: {e}")))
}

/// Put back the LUTs the metadata read left out as bulk data. Missing one
/// would not fail; it would window wrongly, or colour a palette image grey.
fn restore_luts(meta: &InstanceMeta, obj: &mut InMemDicomObject) -> Result<(), RenderError> {
    for path in &meta.bulk {
        let (top, steps) = path.steps();
        let last = steps.last().map_or(top, |&(_, tag)| tag);
        if last != LUT_DATA && !PALETTE_DATA.contains(&last) {
            continue;
        }
        let value = meta.read_bulk(path).map_err(read_error)?;
        let mut bytes = Vec::with_capacity(value.len() as usize);
        for payload in value.parts.iter().flatten() {
            let chunk = payload.bytes().map_err(|e| RenderError::Failed(format!("cannot read LUT {path}: {e}")))?;
            bytes.extend_from_slice(&chunk);
        }
        let words: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        put_at(obj, top, &steps, DataElement::new(last, VR::OW, PrimitiveValue::U16(words.into())));
    }
    Ok(())
}

/// Put `element` at the place `top` and `steps` name.
fn put_at(obj: &mut InMemDicomObject, top: Tag, steps: &[(usize, Tag)], element: DataElement<InMemDicomObject>) {
    match steps.split_first() {
        None => {
            obj.put(element);
        }
        Some((&(item, _), rest)) => {
            let child = steps[0].1;
            obj.update_value(top, |value| {
                if let Some(target) = value.items_mut().and_then(|items| items.get_mut(item)) {
                    put_at(target, child, rest, element.clone());
                }
            });
        }
    }
}

/// Keep only the frame's item of the Per-Frame Functional Groups, so that
/// what the decoder reads for "frame 1" — rescale, window — is this frame's.
fn keep_frame_group(obj: &mut InMemDicomObject, frame: u32) {
    obj.update_value(PER_FRAME_FUNCTIONAL_GROUPS, |value| {
        if let Some(items) = value.items_mut()
            && items.len() >= frame as usize
        {
            let item = items.remove(frame as usize - 1);
            items.clear();
            items.push(item);
        }
    });
}

fn encode(image: &DynamicImage, format: ImageFormat) -> Result<Rendered, RenderError> {
    let mut bytes = Vec::new();
    let failed = |e: image::ImageError| RenderError::Failed(format!("cannot encode the image: {e}"));
    match format {
        ImageFormat::Jpeg { quality } => {
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
                .encode_image(image)
                .map_err(failed)?;
        }
        ImageFormat::Png => {
            image.write_with_encoder(image::codecs::png::PngEncoder::new(&mut bytes)).map_err(failed)?;
        }
    }
    Ok(Rendered { bytes, media_type: format.media_type() })
}

// ── Attribute helpers ────────────────────────────────────────────────────────

fn int(obj: &InMemDicomObject, tag: Tag) -> Option<u64> {
    let elem = obj.element(tag).ok()?;
    elem.to_int::<i64>()
        .ok()
        .and_then(|v| u64::try_from(v).ok())
        .or_else(|| elem.to_str().ok()?.trim().parse().ok())
}

fn floats(obj: &InMemDicomObject, tag: Tag) -> Vec<f64> {
    obj.element(tag).ok().and_then(|e| e.to_multi_float64().ok()).unwrap_or_default()
}

fn strings(obj: &InMemDicomObject, tag: Tag) -> Vec<String> {
    obj.element(tag)
        .ok()
        .and_then(|e| e.to_multi_str().ok().map(|v| v.iter().map(|s| s.trim().to_string()).collect()))
        .unwrap_or_default()
}

fn first_item(obj: &InMemDicomObject, tag: Tag) -> Option<&InMemDicomObject> {
    obj.element(tag).ok()?.items()?.first()
}

/// Whether the instance has the element, as a value or as bulk data.
fn has_element(meta: &InstanceMeta, path: TagPath) -> bool {
    meta.bulk.contains(&path) || path.top_level_tag().is_some_and(|tag| meta.dataset.element(tag).is_ok())
}
