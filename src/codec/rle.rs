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
//! RLE Lossless (PS3.5 Annex G), decoded and encoded here rather than by
//! `dicom-transfer-syntax-registry` 0.10, whose decoder shifts 8-bit
//! single-sample frames by one pixel, reports YBR_FULL frames as RGB without
//! converting them, and handles neither 1-bit frames nor encoding.
//!
//! The one place that knows RLE (plan 49): rendering decodes single frames
//! with it, and `transcode_dataset` whole instances.
//!
//! **Bits Allocated 1** (binary segmentations): a frame is one segment whose
//! decoded byte plane is the frame's native bit packing — `ceil(rows ×
//! columns / 8)` bytes, first pixel in the least significant bit — padded to
//! a whole byte per frame. Native multi-frame pixel data has no such padding
//! (PS3.5 §8.1.1), so frames are joined and split at the bit level.

use std::sync::atomic::{AtomicU64, Ordering};

pub const RLE_LOSSLESS: &str = "1.2.840.10008.1.2.5";

/// Largest native pixel data transcoding decodes to; `[render]
/// max_decoded_bytes`, set at startup.
static MAX_DECODED_BYTES: AtomicU64 = AtomicU64::new(256 << 20);

pub fn set_max_decoded_bytes(max: u64) {
    MAX_DECODED_BYTES.store(max, Ordering::Relaxed);
}

pub fn max_decoded_bytes() -> u64 {
    MAX_DECODED_BYTES.load(Ordering::Relaxed)
}

/// A malformed frame, or a geometry RLE cannot carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RleError(pub String);

impl std::fmt::Display for RleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RleError {}

fn err(message: impl Into<String>) -> RleError {
    RleError(message.into())
}

/// The shape of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// Rows × Columns.
    pub pixels: usize,
    pub samples: usize,
    pub bits_allocated: u16,
}

impl Geometry {
    /// Segments per frame, and each segment's decoded length.
    fn layout(&self) -> Result<(usize, usize), RleError> {
        match (self.samples, self.bits_allocated) {
            (1, 1) => Ok((1, self.pixels.div_ceil(8))),
            (1 | 3, 8 | 16 | 32) => Ok((self.samples * self.bits_allocated as usize / 8, self.pixels)),
            (samples, bits) => Err(err(format!("{samples} sample(s) of {bits} bits are not supported in RLE"))),
        }
    }

    /// Bytes of one decoded frame on its own (for 1 bit: rounded up).
    pub fn frame_len(&self) -> Result<usize, RleError> {
        let (segments, len) = self.layout()?;
        Ok(match self.bits_allocated {
            1 => len,
            _ => segments * len,
        })
    }

    /// Bytes of `frames` frames as native pixel data, before even padding.
    pub fn native_len(&self, frames: usize) -> Result<usize, RleError> {
        match self.bits_allocated {
            1 => {
                self.layout()?;
                Ok((frames * self.pixels).div_ceil(8))
            }
            _ => Ok(frames * self.frame_len()?),
        }
    }
}

/// One RLE frame as native, interleaved (Planar Configuration 0), little
/// endian samples. A 1-bit frame comes back bit-packed, `ceil(pixels / 8)`
/// bytes.
pub fn decode(frame: &[u8], geometry: Geometry) -> Result<Vec<u8>, RleError> {
    let (expected_segments, plane_len) = geometry.layout()?;
    if frame.len() < 64 {
        return Err(err(format!("{} bytes, shorter than its header", frame.len())));
    }
    let word = |i: usize| u32::from_le_bytes(frame[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
    let segments = word(0);
    if segments != expected_segments {
        return Err(err(format!(
            "{segments} segment(s) for {} sample(s) of {} bits",
            geometry.samples, geometry.bits_allocated
        )));
    }
    let mut offsets: Vec<usize> = (1..=segments).map(word).collect();
    offsets.push(frame.len());

    if geometry.bits_allocated == 1 {
        let (start, end) = (offsets[0], offsets[1]);
        if start > end || end > frame.len() {
            return Err(err("segment 1 lies outside the frame"));
        }
        let mut plane = packbits(&frame[start..end], plane_len);
        plane.resize(plane_len, 0);
        return Ok(plane);
    }

    let bytes_per_sample = geometry.bits_allocated as usize / 8;
    let samples = geometry.samples;
    let mut out = vec![0u8; plane_len * samples * bytes_per_sample];
    for segment in 0..segments {
        let (start, end) = (offsets[segment], offsets[segment + 1]);
        if start > end || end > frame.len() {
            return Err(err(format!("segment {} lies outside the frame", segment + 1)));
        }
        let plane = packbits(&frame[start..end], plane_len);
        // Segments run most significant byte first, sample by sample.
        let (sample, msb_index) = (segment / bytes_per_sample, segment % bytes_per_sample);
        let byte = bytes_per_sample - 1 - msb_index;
        for (p, &value) in plane.iter().enumerate() {
            out[(p * samples + sample) * bytes_per_sample + byte] = value;
        }
    }
    Ok(out)
}

/// Decode every frame and join them as native pixel data, padded to an even
/// length. Refused when the result would exceed `max_bytes`.
pub fn decode_frames<'a>(
    frames: impl ExactSizeIterator<Item = &'a [u8]>,
    geometry: Geometry,
    max_bytes: u64,
) -> Result<Vec<u8>, RleError> {
    let count = frames.len();
    let len = geometry.native_len(count)?;
    if len as u64 > max_bytes {
        return Err(err(format!(
            "decoded pixel data would be {} MiB, over the {} MiB limit ([render] max_decoded_bytes)",
            (len as u64) >> 20,
            max_bytes >> 20
        )));
    }
    let mut out = vec![0u8; len];
    let frame_len = geometry.frame_len()?;
    for (index, frame) in frames.enumerate() {
        let decoded = decode(frame, geometry).map_err(|e| err(format!("frame {}: {e}", index + 1)))?;
        if geometry.bits_allocated == 1 {
            put_bits(&mut out, index * geometry.pixels, &decoded, geometry.pixels);
        } else {
            out[index * frame_len..(index + 1) * frame_len].copy_from_slice(&decoded);
        }
    }
    if out.len() % 2 == 1 {
        out.push(0);
    }
    Ok(out)
}

/// Encode native pixel data holding `frames` frames: one RLE fragment per
/// frame. Interleaved samples are expected (Planar Configuration 0).
pub fn encode_frames(native: &[u8], frames: usize, geometry: Geometry) -> Result<Vec<Vec<u8>>, RleError> {
    let (segments, plane_len) = geometry.layout()?;
    let need = geometry.native_len(frames)?;
    if native.len() < need {
        return Err(err(format!("pixel data is {} bytes, short of the {need} its attributes call for", native.len())));
    }
    let frame_len = geometry.frame_len()?;
    let mut out = Vec::with_capacity(frames);
    for index in 0..frames {
        let planes: Vec<Vec<u8>> = if geometry.bits_allocated == 1 {
            vec![take_bits(native, index * geometry.pixels, geometry.pixels)]
        } else {
            let frame = &native[index * frame_len..(index + 1) * frame_len];
            let bytes_per_sample = geometry.bits_allocated as usize / 8;
            (0..segments)
                .map(|segment| {
                    let (sample, msb_index) = (segment / bytes_per_sample, segment % bytes_per_sample);
                    let byte = bytes_per_sample - 1 - msb_index;
                    (0..plane_len)
                        .map(|p| frame[(p * geometry.samples + sample) * bytes_per_sample + byte])
                        .collect()
                })
                .collect()
        };
        out.push(assemble(&planes));
    }
    Ok(out)
}

/// The 64-byte header and the PackBits segments, padded to an even length.
fn assemble(planes: &[Vec<u8>]) -> Vec<u8> {
    let mut header = vec![0u8; 64];
    header[..4].copy_from_slice(&(planes.len() as u32).to_le_bytes());
    let mut body = Vec::new();
    for (i, plane) in planes.iter().enumerate() {
        let offset = (64 + body.len()) as u32;
        header[4 + i * 4..8 + i * 4].copy_from_slice(&offset.to_le_bytes());
        let mut segment = encode_packbits(plane);
        // Each segment an even length (PS3.5 G.3.1); a no-op pads it.
        if segment.len() % 2 == 1 {
            segment.push(0x80);
        }
        body.extend(segment);
    }
    header.extend(body);
    header
}

/// Copy the first `count` bits of `src` into `dst` from bit `offset` on, bits
/// numbered from the least significant bit of byte 0.
fn put_bits(dst: &mut [u8], offset: usize, src: &[u8], count: usize) {
    let (byte, shift) = (offset / 8, offset % 8);
    for (j, &value) in src.iter().enumerate().take(count.div_ceil(8)) {
        let valid = (count - j * 8).min(8);
        let value = if valid == 8 { value } else { value & ((1u8 << valid) - 1) };
        if let Some(d) = dst.get_mut(byte + j) {
            *d |= value << shift;
        }
        if shift > 0
            && let Some(d) = dst.get_mut(byte + j + 1)
        {
            *d |= value >> (8 - shift);
        }
    }
}

/// `count` bits of `src` from bit `offset` on, as bytes starting at bit 0;
/// the unused bits of the last byte are zero.
fn take_bits(src: &[u8], offset: usize, count: usize) -> Vec<u8> {
    let (byte, shift) = (offset / 8, offset % 8);
    let mut out = vec![0u8; count.div_ceil(8)];
    for (j, o) in out.iter_mut().enumerate() {
        let low = src.get(byte + j).copied().unwrap_or(0) >> shift;
        let high = if shift > 0 { src.get(byte + j + 1).copied().unwrap_or(0) << (8 - shift) } else { 0 };
        *o = low | high;
    }
    let tail = count % 8;
    if tail > 0
        && let Some(last) = out.last_mut()
    {
        *last &= (1u8 << tail) - 1;
    }
    out
}

/// Decode PackBits until `len` bytes are out or the input ends; a short
/// segment leaves the rest zero.
fn packbits(input: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0;
    while i < input.len() && out.len() < len {
        let n = input[i] as i8;
        i += 1;
        match n {
            0..=127 => {
                let count = (n as usize + 1).min(input.len() - i);
                out.extend_from_slice(&input[i..i + count]);
                i += count;
            }
            -127..=-1 => {
                if let Some(&value) = input.get(i) {
                    out.extend(std::iter::repeat_n(value, (1 - n as isize) as usize));
                }
                i += 1;
            }
            -128 => {}
        }
    }
    out.resize(len, 0);
    out
}

/// PackBits: runs of 2–128 equal bytes as a replicate run, the rest as
/// literal runs of up to 128 bytes.
fn encode_packbits(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 128 + 2);
    let mut i = 0;
    while i < input.len() {
        let run = input[i..].iter().take(128).take_while(|&&b| b == input[i]).count();
        if run >= 2 {
            out.push((1 - run as isize) as i8 as u8);
            out.push(input[i]);
            i += run;
            continue;
        }
        // A literal run ends where a run of two or more equal bytes starts.
        let start = i;
        while i < input.len() && i - start < 128 {
            if i + 1 < input.len() && input[i] == input[i + 1] {
                break;
            }
            i += 1;
        }
        out.push((i - start - 1) as u8);
        out.extend_from_slice(&input[start..i]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(segments: &[&[u8]]) -> Vec<u8> {
        let mut header = vec![0u8; 64];
        header[..4].copy_from_slice(&(segments.len() as u32).to_le_bytes());
        let mut body = Vec::new();
        for (i, s) in segments.iter().enumerate() {
            let offset = (64 + body.len()) as u32;
            header[4 + i * 4..8 + i * 4].copy_from_slice(&offset.to_le_bytes());
            body.extend_from_slice(s);
        }
        header.extend(body);
        header
    }

    fn geo(pixels: usize, samples: usize, bits_allocated: u16) -> Geometry {
        Geometry { pixels, samples, bits_allocated }
    }

    /// A deterministic, not too compressible byte pattern.
    fn pattern(len: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..len)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                // Some runs, some noise.
                if i % 7 < 3 { 0xAA } else { x as u8 }
            })
            .collect()
    }

    #[test]
    fn literal_and_repeat_runs_decode() {
        assert_eq!(packbits(&[2, 1, 2, 3, 0xFE, 9], 6), [1, 2, 3, 9, 9, 9]);
        assert_eq!(packbits(&[0x80, 0, 5, 0], 1), [5], "no-op, then stop at the length");
    }

    #[test]
    fn packbits_round_trips() {
        for input in [vec![], vec![7], vec![1, 1], vec![1, 2], vec![0; 300], pattern(1000, 3)] {
            let encoded = encode_packbits(&input);
            assert_eq!(packbits(&encoded, input.len()), input);
        }
    }

    #[test]
    fn eight_bit_mono_is_not_shifted() {
        assert_eq!(decode(&frame(&[&[3, 10, 20, 30, 40, 0]]), geo(4, 1, 8)).unwrap(), [10, 20, 30, 40]);
    }

    #[test]
    fn sixteen_bit_comes_out_little_endian_and_colour_interleaved() {
        // Two pixels: MSB segment, then LSB segment.
        assert_eq!(
            decode(&frame(&[&[1, 0x01, 0x02], &[1, 0x34, 0x56]]), geo(2, 1, 16)).unwrap(),
            [0x34, 0x01, 0x56, 0x02]
        );
        // RGB planes interleaved per pixel.
        let rgb = decode(&frame(&[&[1, 1, 2], &[1, 3, 4], &[1, 5, 6]]), geo(2, 3, 8)).unwrap();
        assert_eq!(rgb, [1, 3, 5, 2, 4, 6]);
    }

    #[test]
    fn a_wrong_segment_count_is_refused() {
        assert!(decode(&frame(&[&[0, 1]]), geo(1, 3, 8)).is_err());
        assert!(decode(&frame(&[&[0, 1], &[0, 1]]), geo(8, 1, 1)).is_err(), "1 bit has one segment");
    }

    #[test]
    fn a_one_bit_frame_decodes_to_its_bit_packing() {
        // 5 × 3 = 15 pixels: two bytes, the last bit unused.
        let packed = [0b1010_0110, 0b0101_0011];
        let decoded = decode(&frame(&[&[1, packed[0], packed[1]]]), geo(15, 1, 1)).unwrap();
        assert_eq!(decoded, packed);
        // A multiple of 8: 4 × 4.
        let decoded = decode(&frame(&[&[0xFF, 0xF0]]), geo(16, 1, 1)).unwrap();
        assert_eq!(decoded, [0xF0, 0xF0]);
        assert!(decode(&frame(&[&[0, 1]]), geo(4, 3, 1)).is_err(), "colour 1 bit");
    }

    #[test]
    fn one_bit_frames_are_joined_at_the_bit_level() {
        // Three 5 × 3 frames: 15 bits each, so frames 2 and 3 start mid-byte.
        let pixels: usize = 15;
        let bits: Vec<bool> = (0..3 * pixels).map(|i| (i * 7 + i / 3) % 5 < 2).collect();
        let mut native = vec![0u8; (3 * pixels).div_ceil(8)];
        for (i, &b) in bits.iter().enumerate() {
            if b {
                native[i / 8] |= 1 << (i % 8);
            }
        }
        let fragments = encode_frames(&native, 3, geo(pixels, 1, 1)).unwrap();
        assert_eq!(fragments.len(), 3);
        for (k, fragment) in fragments.iter().enumerate() {
            // Each frame on its own, starting at bit 0, padding bit clear.
            let decoded = decode(fragment, geo(pixels, 1, 1)).unwrap();
            for i in 0..pixels {
                assert_eq!(decoded[i / 8] >> (i % 8) & 1 == 1, bits[k * pixels + i], "frame {k} pixel {i}");
            }
            assert_eq!(decoded[1] & 0x80, 0);
        }
        let joined = decode_frames(fragments.iter().map(Vec::as_slice), geo(pixels, 1, 1), u64::MAX).unwrap();
        // 45 bits = 6 bytes, already even.
        assert_eq!(joined, native);
    }

    #[test]
    fn every_geometry_round_trips_bit_exact() {
        for (pixels, samples, bits, frames) in [
            (15, 1, 1, 1),
            (16, 1, 1, 1),
            (15, 1, 1, 4),
            (64 * 64, 1, 8, 2),
            (37, 1, 16, 3),
            (21, 3, 8, 2),
            (9, 3, 16, 1),
            (5, 1, 32, 2),
        ] {
            let geometry = geo(pixels, samples, bits);
            let mut native = pattern(geometry.native_len(frames).unwrap(), pixels as u32);
            if bits == 1 && (frames * pixels) % 8 != 0 {
                let last = native.len() - 1;
                native[last] &= (1u8 << ((frames * pixels) % 8)) - 1;
            }
            let fragments = encode_frames(&native, frames, geometry).unwrap();
            assert!(fragments.iter().all(|f| f.len() % 2 == 0));
            let mut decoded =
                decode_frames(fragments.iter().map(Vec::as_slice), geometry, u64::MAX).unwrap();
            if native.len() % 2 == 1 {
                assert_eq!(decoded.pop(), Some(0), "padded to even");
            }
            assert_eq!(decoded, native, "{pixels} px, {samples} × {bits} bits, {frames} frame(s)");
        }
    }

    #[test]
    fn decoding_over_the_limit_is_refused() {
        let fragment = frame(&[&[0x81, 0]]);
        let e = decode_frames([fragment.as_slice()].into_iter(), geo(1 << 20, 1, 8), 1 << 19).unwrap_err();
        assert!(e.0.contains("max_decoded_bytes"), "{e}");
    }
}
