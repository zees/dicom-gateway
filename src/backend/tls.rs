/*
 * DICOM Broker: A DICOM broker translating DIMSE <-> DICOMWeb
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
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};

pub struct OutboundTlsPaths<'a> {
    pub ca_cert: Option<&'a Path>,
    pub client_cert: Option<&'a Path>,
    pub client_key: Option<&'a Path>,
}

pub fn build_rustls_client_config(paths: OutboundTlsPaths<'_>) -> Result<Arc<rustls::ClientConfig>> {
    let root_store = build_root_store(paths.ca_cert)?;
    let builder = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(root_store);

    let config = match (paths.client_cert, paths.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_cert_chain(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .context("Invalid client certificate/private key")?
        }
        _ => builder.with_no_client_auth(),
    };

    Ok(Arc::new(config))
}

pub fn build_reqwest_client(paths: OutboundTlsPaths<'_>) -> Result<reqwest::Client> {
    let mut builder = reqwest::ClientBuilder::new();

    if let Some(ca_path) = paths.ca_cert {
        let roots = load_reqwest_root_certificates(ca_path)?;
        if !roots.is_empty() {
            builder = builder.tls_certs_merge(roots);
        }
    }

    if let (Some(cert_path), Some(key_path)) = (paths.client_cert, paths.client_key) {
        let mut pem = std::fs::read(cert_path)
            .with_context(|| format!("Cannot read client cert {}", cert_path.display()))?;
        pem.extend_from_slice(
            &std::fs::read(key_path)
                .with_context(|| format!("Cannot read client key {}", key_path.display()))?,
        );
        let identity = reqwest::Identity::from_pem(&pem)
            .with_context(|| "Invalid client cert/key PEM for reqwest identity")?;
        builder = builder.identity(identity);
    }

    builder.build().context("Failed to build TLS-enabled HTTP client")
}

fn load_reqwest_root_certificates(path: &Path) -> Result<Vec<reqwest::Certificate>> {
    let mut roots = Vec::new();
    for cert in load_cert_chain(path)? {
        match reqwest::Certificate::from_der(cert.as_ref()) {
            Ok(root) => roots.push(root),
            Err(e) => {
                eprintln!(
                    "[TLS] skipped invalid CA cert while loading reqwest roots from {}: {e}",
                    path.display()
                );
            }
        }
    }
    Ok(roots)
}

fn build_root_store(custom_ca: Option<&Path>) -> Result<rustls::RootCertStore> {
    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        root_store.add(cert).ok();
    }

    if let Some(ca_path) = custom_ca {
        for cert in load_cert_chain(ca_path)? {
            root_store
                .add(cert)
                .with_context(|| format!("Invalid CA certificate in {}", ca_path.display()))?;
        }
    }

    Ok(root_store)
}

fn load_cert_chain(path: &Path) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read certificate file {}", path.display()))?;
    let certs: std::result::Result<Vec<_>, _> =
        rustls_pemfile::certs(&mut Cursor::new(pem)).collect();
    certs.with_context(|| format!("Invalid certificate PEM in {}", path.display()))
}

fn load_private_key(path: &Path) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read private key {}", path.display()))?;
    rustls_pemfile::private_key(&mut Cursor::new(pem))
        .with_context(|| format!("Cannot parse private key in {}", path.display()))?
        .context("No private key found in PEM file")
}