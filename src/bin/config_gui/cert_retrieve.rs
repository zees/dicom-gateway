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
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::parse_x509_certificate;
use super::models::{BackendTlsTarget, DicomWebBackendEdit, DimseClientEdit, RetrievedServerCert};
use super::utils::normalize_dicomweb_endpoint;

#[derive(Debug)]
struct NoCertificateVerification;

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
        ]
    }
}

pub(super) fn retrieve_dimse_server_cert(dc: &DimseClientEdit) -> Result<RetrievedServerCert, String> {
    let host = dc.host.trim();
    if host.is_empty() {
        return Err("DIMSE host is required".to_string());
    }
    let port = dc
        .port
        .trim()
        .parse::<u16>()
        .map_err(|_| "Invalid DIMSE port".to_string())?;
    let server_name = if dc.tls_server_name.trim().is_empty() {
        host.to_string()
    } else {
        dc.tls_server_name.trim().to_string()
    };

    build_retrieved_server_cert(host, port, &server_name)
}

pub(super) fn retrieve_fhir_server_cert(endpoint: &str) -> Result<RetrievedServerCert, String> {
    let (host, port) = extract_https_host_port(endpoint.trim())?;
    build_retrieved_server_cert(&host, port, &host)
}

pub(super) fn retrieve_fhir_oauth_cert(token_endpoint: &str) -> Result<RetrievedServerCert, String> {
    let (host, port) = extract_https_host_port(token_endpoint.trim())?;
    build_retrieved_server_cert(&host, port, &host)
}

pub(super) fn retrieve_dicomweb_server_cert(dw: &DicomWebBackendEdit) -> Result<RetrievedServerCert, String> {
    let endpoint = normalize_dicomweb_endpoint(dw)?;
    let (host, port) = extract_https_host_port(&endpoint)?;
    let server_name = if dw.tls_server_name.trim().is_empty() {
        host.clone()
    } else {
        dw.tls_server_name.trim().to_string()
    };

    build_retrieved_server_cert(&host, port, &server_name)
}

fn build_retrieved_server_cert(host: &str, port: u16, server_name: &str) -> Result<RetrievedServerCert, String> {
    let chain_der = fetch_server_cert_chain(host, port, server_name)?;
    let leaf = chain_der
        .first()
        .ok_or_else(|| "No server certificate received".to_string())?;

    let (_, cert) = parse_x509_certificate(leaf)
        .map_err(|e| format!("Failed to parse server certificate: {e}"))?;

    let sans = cert
        .subject_alternative_name()
        .ok()
        .flatten()
        .map(|san| {
            san.value
                .general_names
                .iter()
                .filter_map(|name| match name {
                    GeneralName::DNSName(name) => Some(format!("DNS:{name}")),
                    GeneralName::IPAddress(bytes) => match bytes.len() {
                        4 => Some(format!("IP:{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])),
                        16 => {
                            let mut b = [0u8; 16];
                            b.copy_from_slice(bytes);
                            Some(format!("IP:{}", std::net::Ipv6Addr::from(b)))
                        }
                        _ => None,
                    },
                    GeneralName::URI(uri) => Some(format!("URI:{uri}")),
                    GeneralName::RFC822Name(name) => Some(format!("EMAIL:{name}")),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let server_name_hint = sans
        .iter()
        .find_map(|entry| entry.strip_prefix("DNS:").map(|s| s.to_string()))
        .unwrap_or_else(|| server_name.to_string());

    Ok(RetrievedServerCert {
        host: host.to_string(),
        port,
        server_name_hint,
        subject: format!("{}", cert.subject()),
        issuer: format!("{}", cert.issuer()),
        serial: cert.raw_serial_as_string(),
        not_before: cert
            .validity()
            .not_before
            .to_rfc2822()
            .unwrap_or_else(|_| cert.validity().not_before.to_string()),
        not_after: cert
            .validity()
            .not_after
            .to_rfc2822()
            .unwrap_or_else(|_| cert.validity().not_after.to_string()),
        sans,
        chain_der,
    })
}

fn extract_https_host_port(base_url: &str) -> Result<(String, u16), String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err("DICOMWeb base URL is required".to_string());
    }

    let mut parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| format!("Invalid DICOMWeb base URL: {e}"))?;

    if parsed.scheme() == "http" {
        parsed
            .set_scheme("https")
            .map_err(|_| "Failed to switch URL scheme to https".to_string())?;
    }

    if parsed.scheme() != "https" {
        return Err("TLS certificate retrieval requires an http(s) base URL".to_string());
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "DICOMWeb URL is missing host".to_string())?
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    Ok((host, port))
}

fn fetch_server_cert_chain(host: &str, port: u16, server_name: &str) -> Result<Vec<Vec<u8>>, String> {
    let addr = format!("{host}:{port}");
    let mut socket = TcpStream::connect(&addr)
        .map_err(|e| format!("TLS probe connect failed to {addr}: {e}"))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("Cannot set read timeout: {e}"))?;
    socket
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| format!("Cannot set write timeout: {e}"))?;

    let config = rustls::ClientConfig::builder_with_protocol_versions(&[
        &rustls::version::TLS13,
        &rustls::version::TLS12,
    ])
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
    .with_no_client_auth();

    let server_name = rustls::pki_types::ServerName::try_from(server_name.to_string())
        .map_err(|_| format!("Invalid TLS server name: {server_name}"))?;
    let mut conn = rustls::ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("TLS client initialization failed: {e}"))?;

    while conn.is_handshaking() {
        conn.complete_io(&mut socket)
            .map_err(|e| format!("TLS handshake failed: {e}"))?;
    }

    let certs = conn
        .peer_certificates()
        .ok_or_else(|| "Server did not provide certificate chain".to_string())?;
    Ok(certs.iter().map(|c| c.as_ref().to_vec()).collect())
}

pub(super) fn persist_backend_trusted_ca(
    base_dir: &Path,
    target: BackendTlsTarget,
    chain_der: &[Vec<u8>],
) -> Result<PathBuf, String> {
    if chain_der.is_empty() {
        return Err("No certificates to persist".to_string());
    }

    let file_name = match target {
        BackendTlsTarget::Dimse => "dimse-backend-trusted-ca.pem",
        BackendTlsTarget::DicomWeb => "dicomweb-backend-trusted-ca.pem",
        BackendTlsTarget::FhirEndpoint => "fhir-endpoint-trusted-ca.pem",
        BackendTlsTarget::FhirOAuth => "fhir-oauth-trusted-ca.pem",
    };
    let path = base_dir.join(file_name);

    let mut pem = String::new();
    for der in chain_der {
        pem.push_str(&der_to_pem(der));
    }

    std::fs::write(&path, pem)
        .map_err(|e| format!("Failed to write trusted certificate file {}: {e}", path.display()))?;

    Ok(path)
}

fn der_to_pem(der: &[u8]) -> String {
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push('\n');
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}
