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
//! Decoded samples to an 8-bit image.
//!
//! `dicom-pixeldata` does monochrome 8/16-bit and RGB. Two kinds it would get
//! wrong or refuse are done here: Palette Color, which it would show as grey
//! indices, and 32-bit monochrome, which RT Dose uses.

use dicom_core::Tag;
use dicom_object::{FileDicomObject, InMemDicomObject};
use dicom_pixeldata::{
    ConvertOptions, DecodedPixelData, ModalityLutOption, PhotometricInterpretation, PixelRepresentation,
    VoiLutFunction, VoiLutOption, WindowLevel,
};
use image::{DynamicImage, GrayImage, RgbImage};

use super::{RenderError, Window};

const PALETTE_DESCRIPTORS: [Tag; 3] = [Tag(0x0028, 0x1101), Tag(0x0028, 0x1102), Tag(0x0028, 0x1103)];

pub(super) fn to_image(
    decoded: &DecodedPixelData<'_>,
    obj: &FileDicomObject<InMemDicomObject>,
    window: Option<Window>,
) -> Result<DynamicImage, RenderError> {
    let failed = |e: dicom_pixeldata::Error| RenderError::Failed(format!("cannot convert the frame: {e}"));
    let pi = decoded.photometric_interpretation();
    if decoded.samples_per_pixel() == 1 && *pi == PhotometricInterpretation::PaletteColor {
        return palette(decoded, obj);
    }
    if decoded.samples_per_pixel() == 1 && decoded.bits_allocated() == 32 {
        return mono32(decoded, window).map_err(failed);
    }

    let voi = match window {
        Some(w) => VoiLutOption::CustomWithFunction(WindowLevel { center: w.center, width: w.width }, w.function),
        // Without a stored window or VOI LUT the conversion normalises
        // anyway, but warns about it on every frame.
        None if decoded.window().map_err(failed)?.is_none()
            && decoded.voi_lut_sequence().map_err(failed)?.is_none() =>
        {
            VoiLutOption::Normalize
        }
        None => VoiLutOption::Default,
    };
    if voi == VoiLutOption::Normalize && decoded.samples_per_pixel() == 1 && is_constant(decoded) {
        // Normalising has nothing to stretch, and would show it white: an
        // empty segmentation frame or dose plane looked solid. It is all the
        // minimum, so black (white in MONOCHROME1).
        let mut image = DynamicImage::ImageLuma8(GrayImage::new(decoded.columns(), decoded.rows()));
        if *pi == PhotometricInterpretation::Monochrome1 {
            image.invert();
        }
        return Ok(image);
    }
    let options = ConvertOptions::new()
        .with_modality_lut(ModalityLutOption::Default)
        .with_voi_lut(voi)
        .force_8bit();
    let image = decoded.to_dynamic_image_with_options(0, &options).map_err(failed)?;
    Ok(match image {
        DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_) => image,
        DynamicImage::ImageLuma16(_) | DynamicImage::ImageLumaA8(_) | DynamicImage::ImageLumaA16(_) => {
            DynamicImage::ImageLuma8(image.to_luma8())
        }
        other => DynamicImage::ImageRgb8(other.to_rgb8()),
    })
}

/// Whether every sample of the frame holds the same value.
fn is_constant(decoded: &DecodedPixelData<'_>) -> bool {
    let Ok(data) = decoded.frame_data(0) else { return false };
    let size = usize::from(decoded.bits_allocated()).div_ceil(8).max(1);
    let mut samples = data.chunks_exact(size);
    match samples.next() {
        Some(first) => samples.all(|s| s == first),
        None => false,
    }
}

/// Native YBR_FULL_422 — Y1 Y2 Cb Cr per pixel pair — as YBR_FULL triplets.
pub(super) fn expand_ybr_422(pixels: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() / 2 * 3);
    for c in pixels.chunks_exact(4) {
        out.extend_from_slice(&[c[0], c[2], c[3], c[1], c[2], c[3]]);
    }
    out
}

// ── Palette Color ────────────────────────────────────────────────────────────

/// One channel's lookup table, as 8-bit output values.
struct PaletteLut {
    first: i64,
    entries: Vec<u8>,
}

impl PaletteLut {
    fn read(obj: &InMemDicomObject, descriptor: Tag, data: Tag) -> Result<Self, RenderError> {
        let unsupported = |what: &str| RenderError::Unsupported(format!("palette colour LUT: {what}"));
        let d: Vec<i64> = obj
            .element(descriptor)
            .ok()
            .and_then(|e| e.to_multi_int::<i64>().ok())
            .filter(|d| d.len() == 3)
            .ok_or_else(|| unsupported("descriptor missing or malformed"))?;
        // 0 stands for 2^16 entries; the first mapped value may be stored signed.
        let count = if d[0] <= 0 { 65536 } else { d[0] as usize };
        let first = if d[1] < 0 { d[1] & 0xFFFF } else { d[1] };
        let bytes = obj
            .element(data)
            .ok()
            .and_then(|e| e.to_bytes().ok().map(|b| b.into_owned()))
            .filter(|b| !b.is_empty())
            .ok_or_else(|| unsupported("LUT data missing"))?;
        let words = || bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]]));
        let entries: Vec<u8> = match d[2] {
            16 => words().map(|w| (w >> 8) as u8).collect(),
            // 8-bit entries are packed two to a word; some writers put one
            // in each word instead.
            8 if bytes.len() >= count * 2 && count > 1 => words().map(|w| (w & 0xFF) as u8).collect(),
            8 => bytes.clone(),
            bits => return Err(unsupported(&format!("{bits}-bit entries"))),
        };
        if entries.len() < count {
            return Err(unsupported(&format!("{} entries where the descriptor says {count}", entries.len())));
        }
        Ok(Self { first, entries: entries[..count].to_vec() })
    }

    fn map(&self, index: i64) -> u8 {
        let i = (index - self.first).clamp(0, self.entries.len() as i64 - 1);
        self.entries[i as usize]
    }
}

fn palette(decoded: &DecodedPixelData<'_>, obj: &FileDicomObject<InMemDicomObject>) -> Result<DynamicImage, RenderError> {
    let luts = PALETTE_DESCRIPTORS
        .iter()
        .zip(super::PALETTE_DATA)
        .map(|(&descriptor, data)| PaletteLut::read(obj, descriptor, data))
        .collect::<Result<Vec<_>, _>>()?;
    let data = decoded
        .frame_data(0)
        .map_err(|e| RenderError::Failed(format!("cannot read the frame: {e}")))?;
    let indices: Vec<i64> = match decoded.bits_allocated() {
        8 => data.iter().map(|&b| i64::from(b)).collect(),
        16 => data.chunks_exact(2).map(|c| i64::from(u16::from_le_bytes([c[0], c[1]]))).collect(),
        bits => return Err(RenderError::Unsupported(format!("palette colour with {bits} bits allocated"))),
    };
    let rgb: Vec<u8> = indices.iter().flat_map(|&i| [luts[0].map(i), luts[1].map(i), luts[2].map(i)]).collect();
    RgbImage::from_raw(decoded.columns(), decoded.rows(), rgb)
        .map(DynamicImage::ImageRgb8)
        .ok_or_else(|| RenderError::Failed("the frame is shorter than Rows × Columns".into()))
}

// ── 32-bit monochrome ────────────────────────────────────────────────────────

fn mono32(decoded: &DecodedPixelData<'_>, window: Option<Window>) -> dicom_pixeldata::Result<DynamicImage> {
    let data = decoded.frame_data(0)?;
    let bits = u32::from(decoded.bits_stored()).clamp(1, 32);
    let signed = decoded.pixel_representation() == PixelRepresentation::Signed;
    let rescale = decoded.rescale()?.first().copied();
    let (slope, intercept) = rescale.map_or((1.0, 0.0), |r| (r.slope, r.intercept));

    let values: Vec<f64> = data
        .chunks_exact(4)
        .map(|c| {
            let raw = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            let raw = if bits < 32 { raw & ((1u32 << bits) - 1) } else { raw };
            let sample = if signed && bits < 32 && raw >> (bits - 1) & 1 == 1 {
                i64::from(raw) - (1i64 << bits)
            } else if signed {
                i64::from(raw as i32)
            } else {
                i64::from(raw)
            };
            sample as f64 * slope + intercept
        })
        .collect();

    let window = window.or_else(|| {
        let stored = decoded.window().ok().flatten()?.first().copied()?;
        let function = decoded
            .voi_lut_function()
            .ok()
            .flatten()
            .and_then(|f| f.first().copied())
            .unwrap_or_default();
        Some(Window { center: stored.center, width: stored.width, function })
    });
    let pixels: Vec<u8> = match window {
        Some(w) => values.iter().map(|&v| apply_window(v, w)).collect(),
        None => {
            let (min, max) = values
                .iter()
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), &v| (lo.min(v), hi.max(v)));
            let span = max - min;
            values
                .iter()
                .map(|&v| if span > 0.0 { ((v - min) / span * 255.0).round() as u8 } else { 0 })
                .collect()
        }
    };

    let mut image = DynamicImage::ImageLuma8(
        GrayImage::from_raw(decoded.columns(), decoded.rows(), pixels).expect("one value per pixel"),
    );
    if *decoded.photometric_interpretation() == PhotometricInterpretation::Monochrome1 {
        image.invert();
    }
    Ok(image)
}

/// The VOI LUT functions of PS3.3 C.11.2.1.2, to 0..=255.
pub(super) fn apply_window(x: f64, w: Window) -> u8 {
    let (c, width) = (w.center, w.width);
    let y = match w.function {
        VoiLutFunction::Linear => {
            let width = width.max(1.0);
            if x <= c - 0.5 - (width - 1.0) / 2.0 {
                0.0
            } else if x > c - 0.5 + (width - 1.0) / 2.0 {
                // Also every value above the threshold of a width-1 window.
                1.0
            } else {
                (x - (c - 0.5)) / (width - 1.0) + 0.5
            }
        }
        VoiLutFunction::LinearExact => {
            let width = width.max(f64::MIN_POSITIVE);
            ((x - c) / width + 0.5).clamp(0.0, 1.0)
        }
        VoiLutFunction::Sigmoid => 1.0 / (1.0 + (-4.0 * (x - c) / width.max(f64::MIN_POSITIVE)).exp()),
    };
    (y.clamp(0.0, 1.0) * 255.0).round() as u8
}
