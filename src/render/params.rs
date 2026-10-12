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
//! The rendered resource's query parameters, in PS3.18 §8.3.5.1's syntax:
//! `window=center,width[,function]`, `viewport=vw,vh`, `quality=1..100`,
//! plus `frame=` and `format=jpeg|png` for the archive browser.
//!
//! `annotation=` and anything else unknown is ignored (Decision 8).

use std::collections::HashMap;

use dicom_pixeldata::VoiLutFunction;

use super::{ImageFormat, RenderError, RenderRequest, Window, DEFAULT_QUALITY};

/// The largest viewport side asked for; more is a typo, not a screen.
const VIEWPORT_MAX: u32 = 16384;

pub fn parse_query(query: &HashMap<String, String>) -> Result<RenderRequest, RenderError> {
    let bad = |m: String| RenderError::BadRequest(m);
    let mut req = RenderRequest::default();

    if let Some(frame) = query.get("frame") {
        req.frame = frame
            .trim()
            .parse()
            .ok()
            .filter(|&f| f >= 1)
            .ok_or_else(|| bad(format!("frame={frame}: expected a frame number from 1")))?;
    }

    if let Some(window) = query.get("window") {
        req.window = Some(parse_window(window)?);
    }

    if let Some(viewport) = query.get("viewport") {
        let parts: Vec<&str> = viewport.split(',').map(str::trim).collect();
        let side = |s: &str| s.parse::<u32>().ok().filter(|&n| (1..=VIEWPORT_MAX).contains(&n));
        req.viewport = match parts.as_slice() {
            [w, h] => Some((
                side(w).ok_or_else(|| bad(format!("viewport={viewport}: width must be 1..{VIEWPORT_MAX}")))?,
                side(h).ok_or_else(|| bad(format!("viewport={viewport}: height must be 1..{VIEWPORT_MAX}")))?,
            )),
            [_, _, _, _, _, _] => {
                return Err(bad(format!("viewport={viewport}: cropping (sx,sy,sw,sh) is not supported")));
            }
            _ => return Err(bad(format!("viewport={viewport}: expected width,height"))),
        };
    }

    let quality = match query.get("quality") {
        Some(q) => q
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|q| (1..=100).contains(q))
            .ok_or_else(|| bad(format!("quality={q}: expected 1..100")))?,
        None => DEFAULT_QUALITY,
    };
    req.format = match query.get("format").map(|f| f.trim().to_ascii_lowercase()).as_deref() {
        None | Some("jpeg" | "jpg") => ImageFormat::Jpeg { quality },
        Some("png") => ImageFormat::Png,
        Some(other) => return Err(bad(format!("format={other}: expected jpeg or png"))),
    };
    Ok(req)
}

fn parse_window(text: &str) -> Result<Window, RenderError> {
    let bad = || {
        RenderError::BadRequest(format!(
            "window={text}: expected center,width[,linear|linear-exact|sigmoid] with width > 0"
        ))
    };
    let parts: Vec<&str> = text.split(',').map(str::trim).collect();
    let (center, width, function) = match parts.as_slice() {
        [c, w] => (c, w, None),
        [c, w, f] => (c, w, Some(*f)),
        _ => return Err(bad()),
    };
    let center: f64 = center.parse().ok().filter(|v: &f64| v.is_finite()).ok_or_else(bad)?;
    let width: f64 = width.parse().ok().filter(|v: &f64| v.is_finite() && *v > 0.0).ok_or_else(bad)?;
    let function = match function.map(str::to_ascii_lowercase).as_deref() {
        None | Some("linear") => VoiLutFunction::Linear,
        Some("linear-exact" | "linear_exact") => VoiLutFunction::LinearExact,
        Some("sigmoid") => VoiLutFunction::Sigmoid,
        Some(_) => return Err(bad()),
    };
    Ok(Window { center, width, function })
}
