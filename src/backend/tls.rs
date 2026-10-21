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
use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme, SupportedProtocolVersion,
};
use sha2::{Digest, Sha256};

pub struct OutboundTlsPaths<'a> {
    pub ca_cert: Option<&'a Path>,
    pub client_cert: Option<&'a Path>,
    pub client_key: Option<&'a Path>,
}

/// rustls `ClientConfig` for DIMSE-TLS (consumed by `dicom-ul`). TLS 1.3 only.
pub fn build_rustls_client_config(paths: OutboundTlsPaths<'_>) -> Result<Arc<ClientConfig>> {
    let buf: [&Path; 1];
    let ca_certs: &[&Path] = match paths.ca_cert {
        Some(p) => {
            buf = [p];
            &buf
        }
        None => &[],
    };
    let config = build_pinned_rustls_client_config(
        ca_certs,
        paths.client_cert,
        paths.client_key,
        &[&rustls::version::TLS13],
    )?;
    Ok(Arc::new(config))
}

/// reqwest `Client` pinned against any of `ca_certs`. Use when a single client
/// needs to reach multiple servers (e.g. FHIR endpoint + OAuth token endpoint)
/// behind different self-signed certs.
pub fn build_reqwest_client_multi_pin(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> Result<reqwest::Client> {
    reqwest_builder_multi_pin(ca_certs, client_cert, client_key)?
        .build()
        .context("Failed to build TLS-enabled HTTP client")
}

/// reqwest client builder whose TLS backend is the pinning verifier, for the
/// caller to finish. TLS 1.2 + 1.3.
pub fn reqwest_builder(paths: OutboundTlsPaths<'_>) -> Result<reqwest::ClientBuilder> {
    let ca_certs: Vec<&Path> = paths.ca_cert.into_iter().collect();
    reqwest_builder_multi_pin(&ca_certs, paths.client_cert, paths.client_key)
}

fn reqwest_builder_multi_pin(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> Result<reqwest::ClientBuilder> {
    let tls_config = build_pinned_rustls_client_config(
        ca_certs,
        client_cert,
        client_key,
        &[&rustls::version::TLS13, &rustls::version::TLS12],
    )?;
    Ok(reqwest::ClientBuilder::new().use_preconfigured_tls(tls_config))
}

/// Build a rustls `ClientConfig` whose verifier pins the SHA-256 fingerprint
/// of every certificate in `ca_certs`, and otherwise falls back to webpki
/// against the OS trust store. Pinning is required on Windows where
/// `rustls-platform-verifier` ignores extra roots for self-signed leaf certs
/// (see fix history in commit message for details).
pub fn build_pinned_rustls_client_config(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
    protocol_versions: &[&'static SupportedProtocolVersion],
) -> Result<ClientConfig> {
    let provider = Arc::new(default_crypto_provider());

    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }

    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .context("Failed to build webpki verifier")?;

    let mut pinned = HashSet::new();
    for ca_path in ca_certs {
        for cert in load_cert_chain(ca_path)? {
            pinned.insert(cert_fingerprint(&cert));
        }
    }

    let verifier = Arc::new(PinnedThenWebPkiVerifier { pinned, inner });

    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(protocol_versions)
        .context("Unsupported rustls protocol version selection")?
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    let config = match (client_cert, client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_cert_chain(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .context("Invalid client certificate/private key")?
        }
        _ => builder.with_no_client_auth(),
    };

    Ok(config)
}

// ── Pinning verifier ──────────────────────────────────────────────────────────

#[derive(Debug)]
struct PinnedThenWebPkiVerifier {
    pinned: HashSet<[u8; 32]>,
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for PinnedThenWebPkiVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // Pin match on any cert in the chain → accept. Covers "trusted leaf"
        // (self-signed dev server) and "trusted intermediate/root" (server
        // rotates leaves under a custom CA the OS doesn't trust).
        if !self.pinned.is_empty() {
            for cert in std::iter::once(end_entity).chain(intermediates.iter()) {
                if self.pinned.contains(&cert_fingerprint(cert)) {
                    return Ok(ServerCertVerified::assertion());
                }
            }
        }
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn default_crypto_provider() -> CryptoProvider {
    if let Some(p) = CryptoProvider::get_default() {
        return (**p).clone();
    }
    rustls::crypto::aws_lc_rs::default_provider()
}

fn cert_fingerprint(cert: &CertificateDer<'_>) -> [u8; 32] {
    Sha256::digest(cert.as_ref()).into()
}

fn load_cert_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read certificate file {}", path.display()))?;
    let certs: std::result::Result<Vec<_>, _> =
        rustls_pemfile::certs(&mut Cursor::new(pem)).collect();
    certs.with_context(|| format!("Invalid certificate PEM in {}", path.display()))
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read private key {}", path.display()))?;
    rustls_pemfile::private_key(&mut Cursor::new(pem))
        .with_context(|| format!("Cannot parse private key in {}", path.display()))?
        .context("No private key found in PEM file")
}

