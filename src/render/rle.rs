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
//! RLE Lossless (PS3.5 Annex G) decoded here rather than by
//! `dicom-transfer-syntax-registry` 0.10, whose decoder shifts 8-bit
//! single-sample frames by one pixel and reports YBR_FULL frames as RGB
//! without converting them. The result is native pixel data, which the rest
//! of the renderer takes like any other.

use super::RenderError;

pub(super) const RLE_LOSSLESS: &str = "1.2.840.10008.1.2.5";

/// One RLE frame as native, interleaved (Planar Configuration 0), little
/// endian samples.
pub(super) fn decode(frame: &[u8], pixels: usize, samples: usize, bytes_per_sample: usize) -> Result<Vec<u8>, RenderError> {
    let bad = |m: String| RenderError::Failed(format!("bad RLE frame: {m}"));
    if frame.len() < 64 {
        return Err(bad(format!("{} bytes, shorter than its header", frame.len())));
    }
    let word = |i: usize| u32::from_le_bytes(frame[i * 4..i * 4 + 4].try_into().unwrap()) as usize;
    let segments = word(0);
    if segments != samples * bytes_per_sample {
        return Err(bad(format!("{segments} segment(s) for {samples} sample(s) of {bytes_per_sample} byte(s)")));
    }
    let mut offsets: Vec<usize> = (1..=segments).map(word).collect();
    offsets.push(frame.len());

    let mut out = vec![0u8; pixels * samples * bytes_per_sample];
    for segment in 0..segments {
        let (start, end) = (offsets[segment], offsets[segment + 1]);
        if start > end || end > frame.len() {
            return Err(bad(format!("segment {} lies outside the frame", segment + 1)));
        }
        let plane = packbits(&frame[start..end], pixels);
        // Segments run most significant byte first, sample by sample.
        let (sample, msb_index) = (segment / bytes_per_sample, segment % bytes_per_sample);
        let byte = bytes_per_sample - 1 - msb_index;
        for (p, &value) in plane.iter().enumerate() {
            out[(p * samples + sample) * bytes_per_sample + byte] = value;
        }
    }
    Ok(out)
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
    out.truncate(len);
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

    #[test]
    fn literal_and_repeat_runs_decode() {
        assert_eq!(packbits(&[2, 1, 2, 3, 0xFE, 9], 6), [1, 2, 3, 9, 9, 9]);
        assert_eq!(packbits(&[0x80, 0, 5, 0], 1), [5], "no-op, then stop at the length");
    }

    #[test]
    fn eight_bit_mono_is_not_shifted() {
        assert_eq!(decode(&frame(&[&[3, 10, 20, 30, 40, 0]]), 4, 1, 1).unwrap(), [10, 20, 30, 40]);
    }

    #[test]
    fn sixteen_bit_comes_out_little_endian_and_colour_interleaved() {
        // Two pixels: MSB segment, then LSB segment.
        assert_eq!(decode(&frame(&[&[1, 0x01, 0x02], &[1, 0x34, 0x56]]), 2, 1, 2).unwrap(), [0x34, 0x01, 0x56, 0x02]);
        // RGB planes interleaved per pixel.
        let rgb = decode(&frame(&[&[1, 1, 2], &[1, 3, 4], &[1, 5, 6]]), 2, 3, 1).unwrap();
        assert_eq!(rgb, [1, 3, 5, 2, 4, 6]);
    }

    #[test]
    fn a_wrong_segment_count_is_refused() {
        assert!(decode(&frame(&[&[0, 1]]), 1, 3, 1).is_err());
    }
}
