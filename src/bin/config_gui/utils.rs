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
use std::net::IpAddr;
use toml_edit::{value, Table};
use super::models::{CertDetailsEdit, DicomWebBackendEdit};

pub(super) fn set_optional_str(table: &mut Table, key: &str, val: &str) {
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
pub(super) fn set_optional_int(table: &mut Table, key: &str, val: &str) {
    let v = val.trim();
    if v.is_empty() {
        table.remove(key);
    } else if let Ok(n) = v.parse::<i64>() {
        table[key] = value(n);
    }
}

/// Hint text for a blank "per peer / per client" field: the value the gateway
/// would derive from the global cap beside it, mirroring
/// `ScpConfig::effective_max_associations_per_peer` and
/// `DicomWebFrontendConfig::per_client_request_limit`.
///
/// An unparseable global (mid-edit, or empty) yields no hint rather than a
/// misleading number.
pub(super) fn derived_quarter(total: &str) -> String {
    match total.trim().parse::<usize>() {
        Ok(n) => (n / 4).max(1).to_string(),
        Err(_) => String::new(),
    }
}

/// As [`derived_quarter`], for a global cap where `0` means "no cap at all" —
/// a per-client cap cannot outlive the global one it subdivides.
pub(super) fn derived_quarter_or_off(total: &str) -> String {
    match total.trim().parse::<usize>() {
        Ok(0) => "no cap".to_string(),
        _ => derived_quarter(total),
    }
}

pub(super) fn extract_host_from_bind_addr(bind_addr: &str) -> Option<String> {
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

pub(super) fn parse_csv_items(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(super) fn merge_csv_values(base: &str, extra: &str) -> String {
    let mut merged = parse_csv_items(base);
    for item in parse_csv_items(extra) {
        if !merged.iter().any(|existing| existing == &item) {
            merged.push(item);
        }
    }
    merged.join(",")
}

fn parse_ymd_date(input: &str, field_name: &str) -> Result<Option<::time::OffsetDateTime>, String> {
    let text = input.trim();
    if text.is_empty() {
        return Ok(None);
    }

    let mut parts = text.split('-');
    let year = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<i32>()
        .map_err(|_| format!("{field_name} has invalid year"))?;
    let month = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<u8>()
        .map_err(|_| format!("{field_name} has invalid month"))?;
    let day = parts
        .next()
        .ok_or_else(|| format!("{field_name} must be YYYY-MM-DD"))?
        .parse::<u8>()
        .map_err(|_| format!("{field_name} has invalid day"))?;
    if parts.next().is_some() {
        return Err(format!("{field_name} must be YYYY-MM-DD"));
    }

    let month = ::time::Month::try_from(month)
        .map_err(|_| format!("{field_name} has invalid month"))?;
    let date = ::time::Date::from_calendar_date(year, month, day)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    let datetime = date
        .with_hms(0, 0, 0)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    Ok(Some(datetime.assume_utc()))
}

pub(super) fn create_self_signed_cert_and_key(details: &CertDetailsEdit) -> Result<(String, String), String> {
    let mut subject_alt_names = parse_csv_items(&details.san_dns_csv);
    let mut san_ips = parse_csv_items(&details.san_ip_csv);
    if subject_alt_names.is_empty() && san_ips.is_empty() {
        subject_alt_names.push("localhost".to_string());
        san_ips.push("127.0.0.1".to_string());
        san_ips.push("::1".to_string());
    }

    let mut params = rcgen::CertificateParams::new(subject_alt_names)
        .map_err(|e| format!("could not build certificate parameters: {e}"))?;
    let mut dn = rcgen::DistinguishedName::new();
    let common_name = details.common_name.trim();
    dn.push(
        rcgen::DnType::CommonName,
        if common_name.is_empty() {
            "dicom-gateway-selfsigned"
        } else {
            common_name
        },
    );
    let organization = details.organization.trim();
    if !organization.is_empty() {
        dn.push(rcgen::DnType::OrganizationName, organization);
    }
    let organizational_unit = details.organizational_unit.trim();
    if !organizational_unit.is_empty() {
        dn.push(rcgen::DnType::OrganizationalUnitName, organizational_unit);
    }
    let country = details.country.trim();
    if !country.is_empty() {
        dn.push(rcgen::DnType::CountryName, country);
    }
    let state_or_province = details.state_or_province.trim();
    if !state_or_province.is_empty() {
        dn.push(rcgen::DnType::StateOrProvinceName, state_or_province);
    }
    let locality = details.locality.trim();
    if !locality.is_empty() {
        dn.push(rcgen::DnType::LocalityName, locality);
    }
    params.distinguished_name = dn;

    for ip_text in san_ips {
        let ip = ip_text
            .parse::<IpAddr>()
            .map_err(|_| format!("Invalid SAN IP: {ip_text}"))?;
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(ip));
    }

    let not_before = parse_ymd_date(&details.valid_from_ymd, "Valid from")?;
    let not_after = parse_ymd_date(&details.valid_to_ymd, "Valid to")?;
    if let Some(v) = not_before {
        params.not_before = v;
    }
    if let Some(v) = not_after {
        params.not_after = v;
    }
    if params.not_after <= params.not_before {
        return Err("Valid to must be after valid from".to_string());
    }

    let signing_key = rcgen::KeyPair::generate()
        .map_err(|e| format!("could not generate private key: {e}"))?;
    let cert = params
        .self_signed(&signing_key)
        .map_err(|e| format!("could not build certificate: {e}"))?;
    let cert_pem = cert.pem();
    let key_pem = signing_key.serialize_pem();
    Ok((cert_pem, key_pem))
}

pub(super) fn normalize_dicomweb_endpoint(dw: &DicomWebBackendEdit) -> Result<String, String> {
    let endpoint = dw.endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        return Ok(String::new());
    }

    if !dw.use_tls {
        return Ok(endpoint.to_string());
    }

    let mut url = reqwest::Url::parse(endpoint)
        .map_err(|e| format!("Invalid DICOMWeb endpoint: {e}"))?;
    if url.scheme() == "http" {
        url
            .set_scheme("https")
            .map_err(|_| "Failed to switch DICOMWeb URL scheme to https".to_string())?;
    }
    if url.scheme() != "https" {
        return Err("Use TLS is enabled, but base URL is not http(s)".to_string());
    }
    Ok(url.to_string().trim_end_matches('/').to_string())
}

pub(super) fn normalize_backend_path(path: &str) -> String {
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

pub(super) fn compose_dicomweb_base_url(endpoint: &str, path: &str) -> String {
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

pub(super) fn apply_dicomweb_dns_san_fallback(endpoint: &str, sans: &[String]) -> Result<Option<String>, String> {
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

pub(super) fn split_dicomweb_base_url(base_url: &str) -> (String, String) {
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
    fn derived_hint_matches_the_gateways_own_derivation() {
        assert_eq!(derived_quarter("200"), "50");
        assert_eq!(derived_quarter("100"), "25");
        // Never rounds down to zero, which would refuse everything.
        assert_eq!(derived_quarter("2"), "1");
    }

    #[test]
    fn derived_hint_is_empty_while_the_global_field_is_unparseable() {
        assert_eq!(derived_quarter(""), "");
        assert_eq!(derived_quarter("abc"), "");
    }

    #[test]
    fn a_disabled_global_cap_hints_that_the_per_client_cap_is_off_too() {
        assert_eq!(derived_quarter_or_off("0"), "no cap");
        assert_eq!(derived_quarter_or_off("100"), "25");
        // The SCP variant has no "off" state: 0 associations still derives 1.
        assert_eq!(derived_quarter("0"), "1");
    }
}
