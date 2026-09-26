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
//! `Accept` and `Content-Type` values as the media ranges DICOMweb negotiates
//! on: shared by the WADO-RS handlers and the admin request view.

/// One media range of an `Accept` list, or a `Content-Type`.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaRange {
    /// Lower case, e.g. `multipart/related`.
    pub media_type: String,
    /// A multipart's `type` parameter, e.g. `application/dicom`.
    pub part_type: Option<String>,
    pub transfer_syntax: Option<String>,
    /// As written; `None` when absent.
    pub q: Option<String>,
    pub boundary: Option<String>,
}

impl MediaRange {
    /// The quality, 1 when absent or unparsable.
    pub fn quality(&self) -> f32 {
        self.q.as_deref().and_then(|q| q.trim().parse().ok()).unwrap_or(1.0)
    }

    /// Whether the range admits `media_type` (`*/*` and `type/*` included).
    pub fn admits(&self, media_type: &str) -> bool {
        let wanted = media_type.to_ascii_lowercase();
        self.media_type == "*/*"
            || self.media_type == wanted
            || self
                .media_type
                .strip_suffix("/*")
                .is_some_and(|major| wanted.split('/').next() == Some(major))
    }
}

/// An `Accept` or `Content-Type` value as media ranges. Quoted commas are not
/// expected in either.
pub fn media_ranges(value: &str) -> Vec<MediaRange> {
    value
        .split(',')
        .filter_map(|range| {
            let mut parts = range.split(';');
            let media_type = parts.next()?.trim();
            if media_type.is_empty() {
                return None;
            }
            let mut out = MediaRange {
                media_type: media_type.to_ascii_lowercase(),
                part_type: None,
                transfer_syntax: None,
                q: None,
                boundary: None,
            };
            for param in parts {
                let Some((key, val)) = param.split_once('=') else { continue };
                let val = val.trim().trim_matches('"').to_string();
                match key.trim().to_ascii_lowercase().as_str() {
                    "type" => out.part_type = Some(val.to_ascii_lowercase()),
                    "transfer-syntax" => out.transfer_syntax = Some(val),
                    "q" => out.q = Some(val),
                    "boundary" => out.boundary = Some(val),
                    _ => {}
                }
            }
            Some(out)
        })
        .collect()
}

/// Whether an `Accept` value (absent = anything) admits a JSON response.
pub fn accepts_json(accept: Option<&str>) -> bool {
    let Some(accept) = accept.filter(|a| !a.trim().is_empty()) else { return true };
    media_ranges(accept).iter().any(|r| {
        r.quality() > 0.0
            && (r.media_type == "application/dicom+json"
                || r.media_type == "application/json"
                || r.media_type == "application/*"
                || r.media_type == "*/*")
    })
}

/// How a bulk data or frames response may be sent, for a stored media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkFraming {
    /// `multipart/related; type="…"`, one part per value or frame.
    Multipart,
    /// The bare value, when the client asked for the single-part type itself.
    Single,
}

/// Whether `accept` (absent = the default, multipart octet-stream) admits
/// data stored as `media_type` in transfer syntax `ts_uid`: the framing, and
/// the media type to label the parts with.
///
/// A range admits the data when its media type (or the multipart's `type`)
/// matches and its `transfer-syntax`, if any, is `*` or `ts_uid`. Octet-stream
/// without a `transfer-syntax` means Explicit VR Little Endian (PS3.18), so it
/// admits native data only; with `transfer-syntax=*` — what OHIF sends — it
/// admits compressed data as well, labelled as the client asked.
pub fn negotiate_bulk(
    accept: Option<&str>,
    media_type: &str,
    ts_uid: &str,
    native: bool,
) -> Option<(BulkFraming, String)> {
    const OCTET: &str = "application/octet-stream";
    let Some(accept) = accept.filter(|a| !a.trim().is_empty()) else {
        return native.then(|| (BulkFraming::Multipart, OCTET.to_string()));
    };
    // What a range asking for `wanted` would be answered with, if anything.
    let label = |wanted: &str, r: &MediaRange| -> Option<String> {
        let syntax = r.transfer_syntax.as_deref();
        let syntax_ok = syntax.is_none_or(|ts| ts == "*" || ts == ts_uid);
        if wanted == "*/*" || (wanted.ends_with("/*") && r.admits(media_type) && wanted != "application/*") {
            return Some(media_type.to_string());
        }
        if wanted == OCTET || wanted == "application/*" {
            return if native {
                syntax_ok.then(|| OCTET.to_string())
            } else {
                syntax.is_some_and(|ts| ts == "*" || ts == ts_uid).then(|| OCTET.to_string())
            };
        }
        (wanted == media_type && syntax_ok).then(|| media_type.to_string())
    };
    let mut ranges = media_ranges(accept);
    ranges.retain(|r| r.quality() > 0.0);
    ranges.sort_by(|a, b| b.quality().total_cmp(&a.quality()));
    ranges.into_iter().find_map(|r| {
        if r.media_type == "multipart/related" {
            let part = r.part_type.clone().unwrap_or_else(|| OCTET.to_string());
            label(&part, &r).map(|l| (BulkFraming::Multipart, l))
        } else if r.media_type == "*/*" {
            Some((BulkFraming::Multipart, if native { OCTET.to_string() } else { media_type.to_string() }))
        } else {
            label(&r.media_type.clone(), &r).map(|l| (BulkFraming::Single, l))
        }
    })
}

/// The parts of a whole `multipart/related` body, each with its
/// `Content-Type`; a body of any other type is one part of that type.
pub fn split_multipart(content_type: &str, body: bytes::Bytes) -> Result<Vec<(Option<MediaRange>, bytes::Bytes)>, String> {
    let outer = media_ranges(content_type).into_iter().next();
    let Some(boundary) = outer.as_ref().filter(|r| r.media_type == "multipart/related").and_then(|r| r.boundary.clone()) else {
        return Ok(vec![(outer, body)]);
    };
    let delim = format!("--{boundary}");
    let finder = memchr::memmem::Finder::new(delim.as_bytes());
    let starts: Vec<usize> = finder.find_iter(&body).collect();
    let mut parts = Vec::new();
    for pair in starts.windows(2) {
        let start = pair[0] + delim.len();
        if body[start..].starts_with(b"--") {
            break;
        }
        // The part ends with the CRLF before the next delimiter.
        let end = pair[1].saturating_sub(2).max(start);
        let part = body.slice(start..end);
        let head_end = memchr::memmem::find(&part, b"\r\n\r\n").ok_or("a part has no header end")?;
        let head = String::from_utf8_lossy(&part[..head_end]);
        let part_type = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-type")))
            .and_then(|(_, v)| media_ranges(v).into_iter().next());
        parts.push((part_type, part.slice(head_end + 4..)));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OCTET: &str = "application/octet-stream";
    const EXPLICIT: &str = "1.2.840.10008.1.2.1";
    const JLS: &str = "1.2.840.10008.1.2.4.80";

    #[test]
    fn multipart_bodies_split_into_typed_parts() {
        let body = bytes::Bytes::from_static(
            b"--B\r\nContent-Type: image/jls; transfer-syntax=1.2.840.10008.1.2.4.80\r\n\r\nab\r\n--B\r\ncontent-type: application/octet-stream\r\n\r\n\r\n\r\n--B--\r\n",
        );
        let parts = split_multipart("multipart/related; type=\"image/jls\"; boundary=B", body).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].0.as_ref().unwrap().transfer_syntax.as_deref(), Some(JLS));
        assert_eq!(parts[0].1.as_ref(), b"ab");
        assert_eq!(parts[1].1.as_ref(), b"\r\n", "a body may itself hold CRLFs");
        let single = split_multipart("application/octet-stream", bytes::Bytes::from_static(b"xyz")).unwrap();
        assert_eq!(single[0].1.as_ref(), b"xyz");
    }

    #[test]
    fn accept_lists_parse_into_media_ranges() {
        let ranges = media_ranges(
            "multipart/related; type=\"application/dicom\"; transfer-syntax=1.2.840.10008.1.2.4.90, \
             multipart/related; type=\"application/dicom\"; transfer-syntax=*; q=0.5, */*",
        );
        assert_eq!(ranges.len(), 3);
        assert_eq!(ranges[0].part_type.as_deref(), Some("application/dicom"));
        assert_eq!(ranges[1].quality(), 0.5);
        assert_eq!(ranges[2].media_type, "*/*");
    }

    #[test]
    fn json_is_accepted_by_its_types_wildcards_and_by_default() {
        for accept in [None, Some(""), Some("application/dicom+json"), Some("application/json"), Some("*/*")] {
            assert!(accepts_json(accept), "{accept:?}");
        }
        assert!(!accepts_json(Some("application/dicom+xml")));
        assert!(!accepts_json(Some("multipart/related; type=\"application/dicom\"")));
    }

    #[test]
    fn native_bulk_data_defaults_to_multipart_octet_stream() {
        let multi = Some((BulkFraming::Multipart, OCTET.to_string()));
        assert_eq!(negotiate_bulk(None, OCTET, EXPLICIT, true), multi);
        let viewer = "multipart/related; type=\"application/octet-stream\"; transfer-syntax=*";
        assert_eq!(negotiate_bulk(Some(viewer), OCTET, EXPLICIT, true), multi);
        assert_eq!(negotiate_bulk(Some(OCTET), OCTET, EXPLICIT, true), Some((BulkFraming::Single, OCTET.to_string())));
        assert_eq!(negotiate_bulk(Some("image/jpeg"), OCTET, EXPLICIT, true), None);
    }

    #[test]
    fn compressed_frames_need_their_type_or_a_wildcard_syntax() {
        // The OHIF default asks for octet-stream with any syntax: as stored.
        let any = "multipart/related; type=\"application/octet-stream\"; transfer-syntax=*";
        assert_eq!(negotiate_bulk(Some(any), "image/jls", JLS, false), Some((BulkFraming::Multipart, OCTET.to_string())));
        // Octet-stream without a syntax means Explicit VR LE, which we cannot make.
        let plain = "multipart/related; type=\"application/octet-stream\"";
        assert_eq!(negotiate_bulk(Some(plain), "image/jls", JLS, false), None);
        assert_eq!(negotiate_bulk(None, "image/jls", JLS, false), None);
        let jls = "multipart/related; type=\"image/jls\"";
        assert_eq!(negotiate_bulk(Some(jls), "image/jls", JLS, false), Some((BulkFraming::Multipart, "image/jls".to_string())));
        let other = "multipart/related; type=\"image/jls\"; transfer-syntax=1.2.840.10008.1.2.4.81";
        assert_eq!(negotiate_bulk(Some(other), "image/jls", JLS, false), None);
        assert_eq!(negotiate_bulk(Some("image/*"), "image/jls", JLS, false), Some((BulkFraming::Single, "image/jls".to_string())));
    }
}
