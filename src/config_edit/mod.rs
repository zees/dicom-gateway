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
//! Editing a gateway configuration: the parts an editor needs that are not the
//! configuration types themselves.
//!
//! Lives in the library so that every editor — the desktop one and the browser
//! one — reaches the same normalisation, the same warnings and the same
//! `toml_edit` round-trip. Two implementations of these rules would disagree
//! eventually, and the disagreement would be silent.
//!
//! Everything here works on the text an operator typed, not on a parsed
//! [`Config`](crate::config::Config): a field being edited is routinely not yet
//! valid, and an editor still has to do something sensible with it.

pub mod draft;
pub mod new_instance;
pub mod onboard;
pub mod validate;

pub use draft::ConfigDraft;

use std::net::IpAddr;

use toml_edit::{value, Table};

// ── TOML round-trip ───────────────────────────────────────────────────────────

/// Write a string key, or remove it when the field is blank.
pub fn set_optional_str(table: &mut Table, key: &str, val: &str) {
    let v = val.trim();
    if v.is_empty() {
        table.remove(key);
    } else {
        table[key] = value(v);
    }
}

/// Integer counterpart of [`set_optional_str`]: a blank field removes the key so
/// the gateway falls back to its derived default, rather than freezing the
/// current derived value into the file.
///
/// A non-blank but unparseable field leaves the existing key untouched, matching
/// how the other numeric fields silently skip a bad parse instead of clobbering
/// a good stored value.
pub fn set_optional_int(table: &mut Table, key: &str, val: &str) {
    let v = val.trim();
    if v.is_empty() {
        table.remove(key);
    } else if let Ok(n) = v.parse::<i64>() {
        table[key] = value(n);
    }
}

/// Compare two secrets without leaking where they diverge.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

// ── Text fields ───────────────────────────────────────────────────────────────

/// Hint text for a blank "per peer / per client" field.
///
/// Blank means the elastic default: the global cap divided by however many
/// peers are connected, so a lone caller gets all of it. There is no single
/// number to show, hence a word.
pub fn elastic_hint(total: &str) -> String {
    match total.trim().parse::<usize>() {
        Ok(0) => "no cap".to_string(),
        Ok(_) => "shared".to_string(),
        Err(_) => String::new(),
    }
}

/// Host part of a `host:port` bind address, bracketed IPv6 included.
pub fn extract_host_from_bind_addr(bind_addr: &str) -> Option<String> {
    let trimmed = bind_addr.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(stripped) = trimmed.strip_prefix('[')
        && let Some(end) = stripped.find(']') {
            return Some(stripped[..end].to_string());
        }

    if let Some((host, _)) = trimmed.rsplit_once(':')
        && !host.is_empty() {
            return Some(host.to_string());
        }

    Some(trimmed.to_string())
}

/// Split a comma-separated field, dropping empties and surrounding space.
pub fn parse_csv_items(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Append the items of `extra` that `base` does not already list.
pub fn merge_csv_values(base: &str, extra: &str) -> String {
    let mut merged = parse_csv_items(base);
    for item in parse_csv_items(extra) {
        if !merged.iter().any(|existing| existing == &item) {
            merged.push(item);
        }
    }
    merged.join(",")
}

// ── Backend URLs ──────────────────────────────────────────────────────────────

/// A DICOMWeb endpoint as typed, with the scheme reconciled against the TLS
/// checkbox beside it.
///
/// Turning on TLS upgrades an `http://` endpoint rather than rejecting it: the
/// operator has just said what they want, and the URL is the stale half.
pub fn normalize_endpoint(endpoint: &str, use_tls: bool) -> Result<String, String> {
    let endpoint = endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        return Ok(String::new());
    }

    if !use_tls {
        return Ok(endpoint.to_string());
    }

    let mut url = reqwest::Url::parse(endpoint)
        .map_err(|e| format!("Invalid DICOMWeb endpoint: {e}"))?;
    if url.scheme() == "http" {
        url.set_scheme("https")
            .map_err(|_| "Failed to switch DICOMWeb URL scheme to https".to_string())?;
    }
    if url.scheme() != "https" {
        return Err("Use TLS is enabled, but base URL is not http(s)".to_string());
    }
    Ok(url.to_string().trim_end_matches('/').to_string())
}

/// A mount path with exactly one leading slash and no trailing one.
pub fn normalize_backend_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    let mut normalized = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };

    while normalized.len() > 1 && normalized.ends_with('/') {
        normalized.pop();
    }

    normalized
}

/// Join an endpoint and a mount path into the base URL the backend uses.
pub fn compose_dicomweb_base_url(endpoint: &str, path: &str) -> String {
    let endpoint = endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        return String::new();
    }

    let path = normalize_backend_path(path);
    if path.is_empty() {
        endpoint.to_string()
    } else {
        format!("{endpoint}{path}")
    }
}

/// Rewrite an `https://<ip>` endpoint to a DNS name the server's certificate
/// actually carries, when it offers one.
///
/// A certificate is almost never issued for a bare address, so an endpoint
/// written as one fails verification even though the operator pinned the right
/// certificate. Returns `None` when nothing needs changing.
pub fn apply_dns_san_fallback(endpoint: &str, sans: &[String]) -> Result<Option<String>, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut url = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("Invalid DICOMWeb endpoint {trimmed}: {e}"))?;
    let Some(host) = url.host_str() else {
        return Ok(None);
    };
    if host.parse::<IpAddr>().is_err() || url.scheme() != "https" {
        return Ok(None);
    }

    let Some(dns_name) = sans.iter().find_map(|entry| entry.strip_prefix("DNS:")) else {
        return Ok(None);
    };

    url.set_host(Some(dns_name))
        .map_err(|_| format!("Invalid DNS SAN host: {dns_name}"))?;
    let rewritten = url.to_string().trim_end_matches('/').to_string();
    if rewritten == trimmed {
        Ok(None)
    } else {
        Ok(Some(rewritten))
    }
}

/// Inverse of [`compose_dicomweb_base_url`]: `(endpoint, path)` as an editor
/// wants to show them in two fields.
pub fn split_dicomweb_base_url(base_url: &str) -> (String, String) {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }

    let Ok(url) = reqwest::Url::parse(trimmed) else {
        return (trimmed.to_string(), String::new());
    };

    let mut endpoint = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        endpoint.push(':');
        endpoint.push_str(&port.to_string());
    }

    let path = normalize_backend_path(url.path());
    let path = if path == "/" { String::new() } else { path };
    (endpoint, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table_with(key: &str, val: i64) -> Table {
        let mut t = Table::new();
        t[key] = value(val);
        t
    }

    #[test]
    fn a_blank_optional_int_removes_the_key() {
        // Removal, not a written-out zero: an absent key is what makes the
        // gateway derive the value from the global cap beside it.
        let mut t = table_with("max_associations_per_peer", 25);
        set_optional_int(&mut t, "max_associations_per_peer", "   ");
        assert!(t.get("max_associations_per_peer").is_none());
    }

    #[test]
    fn an_explicit_zero_is_written_not_treated_as_blank() {
        // 0 means "disable this cap" and must survive a save round-trip.
        let mut t = Table::new();
        set_optional_int(&mut t, "max_associations_per_peer", "0");
        assert_eq!(
            t["max_associations_per_peer"].as_integer(),
            Some(0),
            "0 opts out of the cap and is not the same as leaving the field blank"
        );
    }

    #[test]
    fn an_unparseable_optional_int_leaves_the_stored_value_alone() {
        // Mid-edit garbage must not clobber a good stored value.
        let mut t = table_with("max_associations_per_peer", 25);
        set_optional_int(&mut t, "max_associations_per_peer", "abc");
        assert_eq!(t["max_associations_per_peer"].as_integer(), Some(25));
    }

    #[test]
    fn a_blank_per_peer_field_hints_that_the_cap_is_shared_not_fixed() {
        // Deliberately not a number: the elastic default has no fixed value,
        // and showing one would imply a ceiling a lone caller does not have.
        assert_eq!(elastic_hint("200"), "shared");
        assert_eq!(elastic_hint("100"), "shared");
    }

    #[test]
    fn a_disabled_global_cap_hints_that_the_per_peer_cap_is_off_too() {
        assert_eq!(elastic_hint("0"), "no cap");
    }

    #[test]
    fn the_hint_is_empty_while_the_global_field_is_unparseable() {
        assert_eq!(elastic_hint(""), "");
        assert_eq!(elastic_hint("abc"), "");
    }

    #[test]
    fn enabling_tls_upgrades_the_endpoint_scheme() {
        assert_eq!(
            normalize_endpoint("http://pacs.example.org/dicomweb/", true).unwrap(),
            "https://pacs.example.org/dicomweb"
        );
        assert_eq!(
            normalize_endpoint("http://pacs.example.org", false).unwrap(),
            "http://pacs.example.org"
        );
        assert!(normalize_endpoint("ftp://pacs.example.org", true).is_err());
        assert_eq!(normalize_endpoint("   ", true).unwrap(), "");
    }

    #[test]
    fn a_base_url_survives_a_split_and_compose_round_trip() {
        for base in [
            "https://pacs.example.org:8443/dicomweb/v1",
            "http://localhost:8080/dicomweb",
            "https://pacs.example.org",
        ] {
            let (endpoint, path) = split_dicomweb_base_url(base);
            assert_eq!(compose_dicomweb_base_url(&endpoint, &path), base, "{base}");
        }
    }

    #[test]
    fn an_ip_endpoint_falls_back_to_a_dns_san() {
        let sans = vec!["DNS:pacs.example.org".to_string(), "IP:10.0.0.5".to_string()];
        assert_eq!(
            apply_dns_san_fallback("https://10.0.0.5:8443", &sans).unwrap(),
            Some("https://10.0.0.5:8443".replace("10.0.0.5", "pacs.example.org"))
        );
        // A name is already usable, and plain HTTP verifies nothing.
        assert_eq!(apply_dns_san_fallback("https://pacs.example.org", &sans).unwrap(), None);
        assert_eq!(apply_dns_san_fallback("http://10.0.0.5", &sans).unwrap(), None);
        // Nothing to fall back to.
        assert_eq!(apply_dns_san_fallback("https://10.0.0.5", &[]).unwrap(), None);
    }

    #[test]
    fn a_bind_address_yields_its_host() {
        assert_eq!(extract_host_from_bind_addr("0.0.0.0:8080").as_deref(), Some("0.0.0.0"));
        assert_eq!(extract_host_from_bind_addr("[::1]:8080").as_deref(), Some("::1"));
        assert_eq!(extract_host_from_bind_addr("pacs.example.org").as_deref(), Some("pacs.example.org"));
        assert_eq!(extract_host_from_bind_addr("  "), None);
    }

    #[test]
    fn csv_values_merge_without_duplicates() {
        assert_eq!(merge_csv_values("a, b", "b,c"), "a,b,c");
        assert_eq!(merge_csv_values("", "a"), "a");
        assert_eq!(parse_csv_items(" a , ,b "), vec!["a".to_string(), "b".to_string()]);
    }
}
