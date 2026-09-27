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
//! Self-signed certificate generation for the frontend and admin listeners.
//!
//! A gateway on a closed network still has to speak TLS, and there is often no
//! CA to ask. Generating the pair from the tray keeps that case from becoming
//! a detour through `openssl` incantations.

use std::net::IpAddr;

use crate::config_edit::parse_csv_items;

/// Subject and validity for a generated certificate, as an editor collects it.
#[derive(Debug, Default, Clone)]
pub struct CertDetails {
    pub common_name: String,
    pub organization: String,
    pub organizational_unit: String,
    pub country: String,
    pub state_or_province: String,
    pub locality: String,
    /// Comma-separated DNS subject alternative names.
    pub san_dns_csv: String,
    /// Comma-separated IP subject alternative names.
    pub san_ip_csv: String,
    /// `YYYY-MM-DD`, or blank for rcgen's default.
    pub valid_from_ymd: String,
    /// `YYYY-MM-DD`, or blank for rcgen's default.
    pub valid_to_ymd: String,
}

/// Generate a self-signed certificate and its key, both PEM encoded.
///
/// With no subject alternative names given at all, the certificate is issued
/// for localhost: a pair valid for nothing would pass generation and fail every
/// handshake afterwards.
pub fn self_signed(details: &CertDetails) -> Result<(String, String), String> {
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
    for (kind, value) in [
        (rcgen::DnType::OrganizationName, details.organization.trim()),
        (
            rcgen::DnType::OrganizationalUnitName,
            details.organizational_unit.trim(),
        ),
        (rcgen::DnType::CountryName, details.country.trim()),
        (
            rcgen::DnType::StateOrProvinceName,
            details.state_or_province.trim(),
        ),
        (rcgen::DnType::LocalityName, details.locality.trim()),
    ] {
        if !value.is_empty() {
            dn.push(kind, value);
        }
    }
    params.distinguished_name = dn;

    for ip_text in san_ips {
        let ip = ip_text
            .parse::<IpAddr>()
            .map_err(|_| format!("Invalid SAN IP: {ip_text}"))?;
        params.subject_alt_names.push(rcgen::SanType::IpAddress(ip));
    }

    if let Some(v) = parse_ymd_date(&details.valid_from_ymd, "Valid from")? {
        params.not_before = v;
    }
    if let Some(v) = parse_ymd_date(&details.valid_to_ymd, "Valid to")? {
        params.not_after = v;
    }
    if params.not_after <= params.not_before {
        return Err("Valid to must be after valid from".to_string());
    }

    let signing_key =
        rcgen::KeyPair::generate().map_err(|e| format!("could not generate private key: {e}"))?;
    let cert = params
        .self_signed(&signing_key)
        .map_err(|e| format!("could not build certificate: {e}"))?;

    Ok((cert.pem(), signing_key.serialize_pem()))
}

/// Parse a `YYYY-MM-DD` field into midnight UTC, or `None` when it is blank.
fn parse_ymd_date(input: &str, field_name: &str) -> Result<Option<time::OffsetDateTime>, String> {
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

    let month =
        time::Month::try_from(month).map_err(|_| format!("{field_name} has invalid month"))?;
    let date = time::Date::from_calendar_date(year, month, day)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    let datetime = date
        .with_hms(0, 0, 0)
        .map_err(|e| format!("{field_name} is not a valid date: {e}"))?;
    Ok(Some(datetime.assume_utc()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::prelude::*;

    fn parse(cert_pem: &str) -> Vec<u8> {
        rustls_pemfile::certs(&mut cert_pem.as_bytes())
            .next()
            .expect("a certificate")
            .expect("valid PEM")
            .to_vec()
    }

    #[test]
    fn a_generated_pair_is_usable_pem() {
        let (cert_pem, key_pem) = self_signed(&CertDetails {
            common_name: "gateway.example.org".into(),
            organization: "IHE-RO".into(),
            san_dns_csv: "gateway.example.org, alt.example.org".into(),
            san_ip_csv: "10.0.0.5".into(),
            ..Default::default()
        })
        .expect("generation succeeds");

        assert!(cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(key_pem.contains("PRIVATE KEY"));

        let der = parse(&cert_pem);
        let (_, cert) = parse_x509_certificate(&der).expect("parses as X.509");
        assert!(cert.subject().to_string().contains("gateway.example.org"));
        assert!(cert.subject().to_string().contains("IHE-RO"));

        let sans: Vec<String> = cert
            .extensions()
            .iter()
            .filter_map(|e| match e.parsed_extension() {
                ParsedExtension::SubjectAlternativeName(san) => Some(san),
                _ => None,
            })
            .flat_map(|san| san.general_names.iter())
            .map(|n| format!("{n:?}"))
            .collect();
        assert!(sans.iter().any(|s| s.contains("gateway.example.org")), "{sans:?}");
        assert!(sans.iter().any(|s| s.contains("alt.example.org")), "{sans:?}");
        // x509-parser renders an IP SAN as its octets, not as text.
        assert!(sans.iter().any(|s| s.contains("[10, 0, 0, 5]")), "{sans:?}");
    }

    /// A certificate valid for nothing would generate cleanly and then fail
    /// every handshake, which is a worse outcome than a sensible default.
    #[test]
    fn no_subject_alt_names_falls_back_to_localhost() {
        let (cert_pem, _) = self_signed(&CertDetails::default()).expect("generation succeeds");
        let der = parse(&cert_pem);
        let (_, cert) = parse_x509_certificate(&der).unwrap();
        assert!(cert.subject().to_string().contains("dicom-gateway-selfsigned"));

        let sans: Vec<String> = cert
            .extensions()
            .iter()
            .filter_map(|e| match e.parsed_extension() {
                ParsedExtension::SubjectAlternativeName(san) => Some(san),
                _ => None,
            })
            .flat_map(|san| san.general_names.iter())
            .map(|n| format!("{n:?}"))
            .collect();
        assert!(sans.iter().any(|s| s.contains("localhost")), "{sans:?}");
        assert!(sans.iter().any(|s| s.contains("[127, 0, 0, 1]")), "{sans:?}");
    }

    #[test]
    fn an_invalid_san_ip_is_rejected() {
        let err = self_signed(&CertDetails {
            san_ip_csv: "not-an-ip".into(),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("Invalid SAN IP"), "{err}");
    }

    #[test]
    fn validity_dates_are_parsed_and_ordered() {
        let details = CertDetails {
            valid_from_ymd: "2026-01-01".into(),
            valid_to_ymd: "2027-01-01".into(),
            ..Default::default()
        };
        assert!(self_signed(&details).is_ok());

        let backwards = CertDetails {
            valid_from_ymd: "2027-01-01".into(),
            valid_to_ymd: "2026-01-01".into(),
            ..Default::default()
        };
        assert!(self_signed(&backwards).unwrap_err().contains("must be after"));

        let wrong_separator = CertDetails {
            valid_from_ymd: "01/01/2026".into(),
            ..Default::default()
        };
        assert!(
            self_signed(&wrong_separator).unwrap_err().contains("invalid year"),
            "the first field is what fails to parse"
        );

        let truncated = CertDetails {
            valid_from_ymd: "2026-01".into(),
            ..Default::default()
        };
        assert!(self_signed(&truncated).unwrap_err().contains("YYYY-MM-DD"));

        let impossible = CertDetails {
            valid_from_ymd: "2026-02-30".into(),
            ..Default::default()
        };
        assert!(self_signed(&impossible).unwrap_err().contains("not a valid date"));
    }
}
