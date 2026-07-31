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
//! The tray icon, rasterised at run time.
//!
//! Drawn in code rather than shipped as a PNG so there is no asset pipeline and
//! no image-decoding dependency, and so the glyph can be tinted by aggregate
//! state.  Freedesktop theme names are deliberately *not* used: they give the
//! application a borrowed, unrecognisable icon (and on Windows/macOS there is no
//! icon theme to borrow from at all).
//!
//! The glyph is a two-way exchange arrow — what a gateway does — on a rounded
//! square tinted by whether anything is running.

/// Rendered at 32×32: large enough for a HiDPI tray to downscale cleanly,
/// small enough that rasterising it on every state change is free.
pub const SIZE: u32 = 32;

/// Aggregate state of the whole folder, which is all a single icon can say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    /// At least one instance is running.
    Running,
    /// Instances exist, none are running.
    Idle,
    /// Nothing to manage — an empty or wrong folder.
    Empty,
}

impl IconState {
    fn background(self) -> [u8; 3] {
        match self {
            IconState::Running => [46, 140, 87],  // green
            IconState::Idle => [96, 102, 112],    // slate
            IconState::Empty => [150, 110, 40],   // amber: needs attention
        }
    }
}

/// Straight-alpha RGBA, row-major, `SIZE`×`SIZE`.
pub fn rgba(state: IconState) -> Vec<u8> {
    let n = SIZE as usize;
    let mut buf = vec![0u8; n * n * 4];

    let bg = state.background();
    let fg = [245u8, 247, 250];

    let size = SIZE as f32;
    let radius = size * 0.26;
    let inset = size * 0.055;

    for y in 0..n {
        for x in 0..n {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // Rounded-square background.
            let cover = rounded_rect_coverage(px, py, inset, size - inset, radius);
            if cover <= 0.0 {
                continue;
            }

            // Glyph on top, alpha-composited over the background.
            let glyph = exchange_glyph_coverage(px, py, size);

            let idx = (y * n + x) * 4;
            for c in 0..3 {
                let base = bg[c] as f32;
                let over = fg[c] as f32;
                buf[idx + c] = (base * (1.0 - glyph) + over * glyph).round() as u8;
            }
            buf[idx + 3] = (cover * 255.0).round() as u8;
        }
    }

    buf
}

/// Antialiased coverage of a rounded square, sampled as a signed distance.
fn rounded_rect_coverage(px: f32, py: f32, lo: f32, hi: f32, radius: f32) -> f32 {
    let half = (hi - lo) / 2.0;
    let cx = lo + half;
    let cy = lo + half;

    // Distance to the rounded box, negative inside.
    let dx = (px - cx).abs() - (half - radius);
    let dy = (py - cy).abs() - (half - radius);
    let outside = dx.max(0.0).hypot(dy.max(0.0));
    let inside = dx.max(dy).min(0.0);
    let distance = outside + inside - radius;

    // One pixel of feathering either side of the edge.
    (0.5 - distance).clamp(0.0, 1.0)
}

/// Two opposed arrows: the gateway translating in both directions.
fn exchange_glyph_coverage(px: f32, py: f32, size: f32) -> f32 {
    // Tuned by eye at 32 px: thinner bars or shorter heads stop reading as
    // arrows once the tray downscales them.
    let bar_h = size * 0.105;
    let head = size * 0.21;
    let left = size * 0.19;
    let right = size * 0.81;

    // Upper arrow points right, lower arrow points left.
    let upper = arrow_coverage(px, py, size * 0.375, left, right, bar_h, head, true);
    let lower = arrow_coverage(px, py, size * 0.625, left, right, bar_h, head, false);
    upper.max(lower)
}

#[allow(clippy::too_many_arguments)]
fn arrow_coverage(
    px: f32,
    py: f32,
    cy: f32,
    left: f32,
    right: f32,
    bar_h: f32,
    head: f32,
    points_right: bool,
) -> f32 {
    let dy = (py - cy).abs();

    // Shaft: a horizontal bar stopping short of the arrowhead.
    let (shaft_lo, shaft_hi) = if points_right {
        (left, right - head * 0.75)
    } else {
        (left + head * 0.75, right)
    };
    let shaft = if px >= shaft_lo && px <= shaft_hi {
        (0.5 + (bar_h / 2.0 - dy)).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // Head: a triangle whose half-height shrinks to zero at the tip.
    let (tip, base) = if points_right {
        (right, right - head)
    } else {
        (left, left + head)
    };
    let along = if points_right {
        (px - base) / (tip - base)
    } else {
        (base - px) / (base - tip)
    };
    let head_cov = if (0.0..=1.0).contains(&along) {
        let half = head * 0.82 * (1.0 - along);
        (0.5 + (half - dy)).clamp(0.0, 1.0)
    } else {
        0.0
    };

    shaft.max(head_cov)
}

/// ARGB32 in network byte order, as the StatusNotifierItem specification wants.
#[cfg(target_os = "linux")]
pub fn argb32(state: IconState) -> Vec<u8> {
    let rgba = rgba(state);
    let mut out = Vec::with_capacity(rgba.len());
    for px in rgba.chunks_exact(4) {
        out.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha_at(buf: &[u8], x: u32, y: u32) -> u8 {
        buf[((y * SIZE + x) * 4 + 3) as usize]
    }

    #[test]
    fn buffer_has_the_declared_size() {
        assert_eq!(rgba(IconState::Running).len(), (SIZE * SIZE * 4) as usize);
    }

    #[test]
    fn corners_are_transparent_and_the_middle_is_opaque() {
        let buf = rgba(IconState::Idle);
        assert_eq!(alpha_at(&buf, 0, 0), 0, "rounded corner should be cut away");
        assert_eq!(alpha_at(&buf, SIZE - 1, SIZE - 1), 0);
        assert_eq!(alpha_at(&buf, SIZE / 2, SIZE / 2), 255);
    }

    #[test]
    fn states_are_visually_distinct() {
        // The tray is the only place a user sees aggregate state at a glance,
        // so the three cases must not collapse to the same pixels.
        let running = rgba(IconState::Running);
        let idle = rgba(IconState::Idle);
        let empty = rgba(IconState::Empty);
        assert_ne!(running, idle);
        assert_ne!(idle, empty);
        assert_ne!(running, empty);
    }

    #[test]
    fn the_glyph_is_actually_drawn() {
        // The arrows must lighten pixels against the background, or the icon is
        // a featureless blob.
        let buf = rgba(IconState::Running);
        let bg = IconState::Running.background();
        let has_light_pixels = buf
            .chunks_exact(4)
            .any(|px| px[3] == 255 && px[0] > bg[0] + 40 && px[1] > bg[1] + 40);
        assert!(has_light_pixels, "no glyph pixels found");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn argb32_reorders_channels() {
        let rgba_buf = rgba(IconState::Running);
        let argb = argb32(IconState::Running);
        assert_eq!(argb.len(), rgba_buf.len());
        // Centre pixel: opaque, and A comes first.
        let mid = (((SIZE / 2) * SIZE + SIZE / 2) * 4) as usize;
        assert_eq!(argb[mid], rgba_buf[mid + 3]);
        assert_eq!(argb[mid + 1], rgba_buf[mid]);
    }
}
