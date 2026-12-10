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
//! Server-side TLS for the frontend listeners.
//!
//! Shared between the DIMSE SCP and the DICOMWeb HTTPS server: both consume a
//! `rustls::ServerConfig` built from the shared `frontend.tls_*` material,
//! optionally with client-certificate verification against
//! `frontend.tls_client_ca`.

use anyhow::{anyhow, Context, Result};
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;

use crate::audit::{context::AuditContext, Actor, AlertKind};
use crate::config::{FrontendClientAuthMode, FrontendConfig};

#[derive(Clone, Copy)]
pub enum FrontendListener {
    Dimse,
    DicomWeb,
}

/// Resolved TLS state for one frontend listener.
pub enum ServerTls {
    /// TLS is not enabled for this listener.
    Disabled,
    /// TLS is enabled but `tls_cert`/`tls_key` are missing and no client
    /// authentication is configured — historic behavior is to warn and fall
    /// back to plaintext. (With client auth configured this is an error
    /// instead: authentication must never silently degrade.)
    MaterialMissing,
    Enabled {
        /// Shared by every accepted connection, so it is `Arc`-wrapped here
        /// rather than at each listener.
        config: Arc<rustls::ServerConfig>,
        client_auth: FrontendClientAuthMode,
    },
}

/// Resolve the TLS configuration for a frontend listener from the shared
/// `[frontend]` TLS settings, failing closed whenever client-certificate
/// authentication is configured but cannot be honored.
pub fn for_listener(frontend: &FrontendConfig, listener: FrontendListener) -> Result<ServerTls> {
    let (enabled, client_auth, name) = match listener {
        FrontendListener::Dimse => (
            frontend.dimse_tls_enabled(),
            frontend.tls_client_auth_dimse,
            "DIMSE",
        ),
        FrontendListener::DicomWeb => (
            frontend.dicomweb_tls_enabled(),
            frontend.tls_client_auth_dicomweb,
            "DICOMWeb",
        ),
    };

    if !enabled {
        if client_auth.enabled() {
            return Err(anyhow!(
                "{name} frontend: client-certificate authentication is configured but TLS is disabled"
            ));
        }
        return Ok(ServerTls::Disabled);
    }

    match (&frontend.tls_cert, &frontend.tls_key) {
        (Some(cert), Some(key)) => {
            let config = build_server_tls(
                cert,
                key,
                frontend.tls_protocol_versions(),
                client_auth,
                frontend.tls_client_ca.as_deref(),
                frontend.tls_crl.as_deref(),
            )?;
            Ok(ServerTls::Enabled {
                config: Arc::new(config),
                client_auth,
            })
        }
        _ if client_auth.enabled() => Err(anyhow!(
            "{name} frontend: client-certificate authentication requires frontend.tls_cert and frontend.tls_key"
        )),
        _ => Ok(ServerTls::MaterialMissing),
    }
}

/// `crl_path` names PEM CRLs checked against each client certificate. A CRL
/// only speaks for its own issuer: a certificate from a CA with no CRL here —
/// an operator's own CA next to the gateway CA — is not refused for want of one.
pub fn build_server_tls(
    cert_path: &Path,
    key_path: &Path,
    protocol_versions: &'static [&'static rustls::SupportedProtocolVersion],
    client_auth: FrontendClientAuthMode,
    client_ca_path: Option<&Path>,
    crl_path: Option<&Path>,
) -> Result<rustls::ServerConfig> {
    let cert_pem = std::fs::read(cert_path)
        .with_context(|| format!("Cannot read TLS certificate {}", cert_path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(cert_pem.as_slice()))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| "Invalid TLS certificate")?;

    let key_pem = std::fs::read(key_path)
        .with_context(|| format!("Cannot read TLS private key {}", key_path.display()))?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_slice()))
        .context("Cannot parse TLS private key")?
        .ok_or_else(|| anyhow!("No private key found in {}", key_path.display()))?;

    let builder = rustls::ServerConfig::builder_with_protocol_versions(protocol_versions);
    let builder = match client_auth {
        FrontendClientAuthMode::Off => builder.with_no_client_auth(),
        mode => {
            let ca_path = client_ca_path.ok_or_else(|| {
                anyhow!(
                    "Client-certificate authentication is enabled but frontend.tls_client_ca is not set"
                )
            })?;
            let roots = load_client_ca(ca_path)?;
            let mut verifier_builder = WebPkiClientVerifier::builder(Arc::new(roots));
            if let Some(crl_path) = crl_path {
                verifier_builder = verifier_builder
                    .with_crls(load_crls(crl_path)?)
                    .only_check_end_entity_revocation()
                    .allow_unknown_revocation_status();
            }
            let verifier_builder = if mode == FrontendClientAuthMode::Optional {
                verifier_builder.allow_unauthenticated()
            } else {
                verifier_builder
            };
            let verifier = verifier_builder.build().with_context(|| {
                format!(
                    "Cannot build client-certificate verifier from {}",
                    ca_path.display()
                )
            })?;
            builder.with_client_cert_verifier(verifier)
        }
    };
    builder
        .with_single_cert(certs, key)
        .context("Invalid TLS certificate or key")
}

/// The client certificate of a TLS connection, attached to each of its
/// requests so the token check can compare the two (plan 31).
#[derive(Clone, Debug, Default)]
pub struct PeerCertificate {
    /// Subject CN of the verified leaf; `None` without a client certificate.
    pub common_name: Option<String>,
}

/// Subject CN of the client certificate the handshake verified.
pub fn peer_common_name(conn: &rustls::ServerConnection) -> Option<String> {
    conn.peer_certificates()
        .and_then(|chain| chain.first())
        .and_then(|leaf| dicom_gateway::pki::common_name(leaf))
}

/// Wraps the TLS acceptor of an axum-server listener so every request of a
/// connection carries its [`PeerCertificate`] as an extension, and a refused
/// handshake is recorded as a node authentication failure.
#[derive(Clone)]
pub struct PeerCertificateAcceptor<A> {
    inner: A,
    audit: Option<Arc<AuditContext>>,
}

impl<A> PeerCertificateAcceptor<A> {
    pub fn new(inner: A, audit: Option<Arc<AuditContext>>) -> Self {
        Self { inner, audit }
    }
}

/// The remote address of an accepted connection.
pub trait PeerAddress {
    fn peer_address(&self) -> Option<std::net::SocketAddr>;
}

impl PeerAddress for tokio::net::TcpStream {
    fn peer_address(&self) -> Option<std::net::SocketAddr> {
        self.peer_addr().ok()
    }
}

/// Record a refused TLS handshake from `peer` (plan 43). Only TLS errors
/// count: a connection that just closes (a port probe, a health check) is
/// no authentication attempt.
pub fn audit_handshake_failure(audit: Option<&AuditContext>, peer: Option<std::net::IpAddr>, error: &std::io::Error) {
    let (Some(audit), Some(ip)) = (audit, peer) else { return };
    if error.kind() != std::io::ErrorKind::InvalidData {
        return;
    }
    let ip = ip.to_string();
    let performer = Actor::http_client(ip.clone(), None);
    audit.peer_alert(AlertKind::NodeAuthentication, &ip, performer, format!("TLS handshake refused: {error}"));
}

impl<A, I, S, T> axum_server::accept::Accept<I, S> for PeerCertificateAcceptor<A>
where
    A: axum_server::accept::Accept<I, S, Stream = tokio_rustls::server::TlsStream<T>>,
    A::Future: Send + 'static,
    A::Service: Send + 'static,
    I: PeerAddress,
    T: Send + 'static,
{
    type Stream = tokio_rustls::server::TlsStream<T>;
    type Service = tower_http::add_extension::AddExtension<A::Service, PeerCertificate>;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<(Self::Stream, Self::Service)>> + Send>,
    >;

    fn accept(&self, stream: I, service: S) -> Self::Future {
        let peer = stream.peer_address().map(|a| a.ip());
        let audit = self.audit.clone();
        let accepting = self.inner.accept(stream, service);
        Box::pin(async move {
            let (stream, service) = accepting.await.inspect_err(|e| audit_handshake_failure(audit.as_deref(), peer, e))?;
            let peer = PeerCertificate { common_name: peer_common_name(stream.get_ref().1) };
            Ok((stream, tower_http::add_extension::AddExtension::new(service, peer)))
        })
    }
}

fn load_crls(path: &Path) -> Result<Vec<rustls::pki_types::CertificateRevocationListDer<'static>>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read certificate revocation list {}", path.display()))?;
    rustls_pemfile::crls(&mut BufReader::new(pem.as_slice()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("Invalid CRL PEM in {}", path.display()))
}

fn load_client_ca(path: &Path) -> Result<RootCertStore> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read client CA certificate {}", path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(pem.as_slice()))
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("Invalid client CA certificate PEM in {}", path.display()))?;
    if certs.is_empty() {
        return Err(anyhow!(
            "No certificates found in client CA file {}",
            path.display()
        ));
    }
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots
            .add(cert)
            .with_context(|| format!("Invalid CA certificate in {}", path.display()))?;
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FrontendClientAuthMode, FrontendConfig};
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose,
        IsCa, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
    };
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{ClientConnection, DigitallySignedStruct, ServerConnection, SignatureScheme};
    use std::path::PathBuf;

    static TLS13_ONLY: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];

    // ── Test PKI ──────────────────────────────────────────────────────────────

    /// Named, not rcgen's default: that changed from P-256 to P-384 in 0.14.11,
    /// which `NoServerVerify` does not offer.
    fn make_key() -> KeyPair {
        KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap()
    }

    fn make_ca(cn: &str) -> CertifiedIssuer<'static, KeyPair> {
        let key = make_key();
        let mut params = CertificateParams::new(vec![]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.distinguished_name.push(DnType::CommonName, cn);
        CertifiedIssuer::self_signed(params, key).unwrap()
    }

    /// (cert PEM, key PEM) for a clientAuth end-entity signed by `ca`.
    fn make_client_cert(ca: &CertifiedIssuer<'_, KeyPair>, cn: &str) -> (String, String) {
        let key = make_key();
        let mut params = CertificateParams::new(vec![]).unwrap();
        params.distinguished_name.push(DnType::CommonName, cn);
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.signed_by(&key, ca).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    fn make_server_cert() -> (String, String) {
        let key = make_key();
        let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        (cert.pem(), key.serialize_pem())
    }

    struct Pki {
        _dir: tempfile::TempDir,
        server_cert: PathBuf,
        server_key: PathBuf,
        client_ca: PathBuf,
        client_cert: PathBuf,
        client_key: PathBuf,
        /// Client cert/key signed by a CA that is NOT in `client_ca`.
        rogue_cert: PathBuf,
        rogue_key: PathBuf,
    }

    impl Pki {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let write = |name: &str, contents: &str| -> PathBuf {
                let p = dir.path().join(name);
                std::fs::write(&p, contents).unwrap();
                p
            };

            let (server_cert, server_key) = make_server_cert();
            let ca = make_ca("test client ca");
            let (client_cert, client_key) = make_client_cert(&ca, "trusted client");
            let rogue_ca = make_ca("rogue ca");
            let (rogue_cert, rogue_key) = make_client_cert(&rogue_ca, "rogue client");

            Self {
                server_cert: write("server-cert.pem", &server_cert),
                server_key: write("server-key.pem", &server_key),
                client_ca: write("client-ca.pem", &ca.pem()),
                client_cert: write("client-cert.pem", &client_cert),
                client_key: write("client-key.pem", &client_key),
                rogue_cert: write("rogue-cert.pem", &rogue_cert),
                rogue_key: write("rogue-key.pem", &rogue_key),
                _dir: dir,
            }
        }

        fn server(&self, client_auth: FrontendClientAuthMode) -> rustls::ServerConfig {
            build_server_tls(
                &self.server_cert,
                &self.server_key,
                &TLS13_ONLY,
                client_auth,
                Some(&self.client_ca),
                None,
            )
            .unwrap()
        }
    }

    // ── Handshake driver ──────────────────────────────────────────────────────

    /// Test-only verifier: the server certificate is not under test here.
    #[derive(Debug)]
    struct NoServerVerify;

    impl ServerCertVerifier for NoServerVerify {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> std::result::Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PKCS1_SHA256,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ED25519,
            ]
        }
    }

    fn client_config(client_cert: Option<(&Path, &Path)>) -> rustls::ClientConfig {
        let builder = rustls::ClientConfig::builder_with_protocol_versions(&[
            &rustls::version::TLS13,
        ])
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoServerVerify));
        match client_cert {
            Some((cert_path, key_path)) => {
                let pem = std::fs::read(cert_path).unwrap();
                let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(pem.as_slice()))
                    .collect::<std::result::Result<_, _>>()
                    .unwrap();
                let key_pem = std::fs::read(key_path).unwrap();
                let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_slice()))
                    .unwrap()
                    .unwrap();
                builder.with_client_auth_cert(certs, key).unwrap()
            }
            None => builder.with_no_client_auth(),
        }
    }

    /// Drive a complete in-memory handshake between the two configs; both
    /// listeners hand exactly such a `ServerConfig` to their TLS acceptor, so
    /// this exercises the same verification path minus the socket plumbing.
    fn handshake(
        server_cfg: rustls::ServerConfig,
        client_cfg: rustls::ClientConfig,
    ) -> std::result::Result<(), rustls::Error> {
        let mut server = ServerConnection::new(Arc::new(server_cfg)).unwrap();
        let mut client =
            ClientConnection::new(Arc::new(client_cfg), ServerName::try_from("localhost").unwrap())
                .unwrap();

        let mut rounds = 0;
        while client.is_handshaking() || server.is_handshaking() {
            rounds += 1;
            assert!(rounds <= 20, "handshake did not converge");

            let mut buf = Vec::new();
            while client.wants_write() {
                client.write_tls(&mut buf).unwrap();
            }
            let mut slice = buf.as_slice();
            while !slice.is_empty() {
                server.read_tls(&mut slice).unwrap();
            }
            server.process_new_packets()?;

            let mut buf = Vec::new();
            while server.wants_write() {
                server.write_tls(&mut buf).unwrap();
            }
            let mut slice = buf.as_slice();
            while !slice.is_empty() {
                client.read_tls(&mut slice).unwrap();
            }
            client.process_new_packets()?;
        }
        Ok(())
    }

    // ── Handshake behavior per client-auth mode ───────────────────────────────

    #[test]
    fn required_accepts_certificate_from_trusted_ca() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Required);
        let client = client_config(Some((&pki.client_cert, &pki.client_key)));
        handshake(server, client).unwrap();
    }

    #[test]
    fn required_rejects_connection_without_certificate() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Required);
        let client = client_config(None);
        assert!(handshake(server, client).is_err());
    }

    #[test]
    fn required_rejects_certificate_from_unknown_ca() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Required);
        let client = client_config(Some((&pki.rogue_cert, &pki.rogue_key)));
        assert!(handshake(server, client).is_err());
    }

    #[test]
    fn optional_accepts_connection_without_certificate() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Optional);
        let client = client_config(None);
        handshake(server, client).unwrap();
    }

    #[test]
    fn optional_accepts_certificate_from_trusted_ca() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Optional);
        let client = client_config(Some((&pki.client_cert, &pki.client_key)));
        handshake(server, client).unwrap();
    }

    #[test]
    fn optional_still_rejects_certificate_from_unknown_ca() {
        // "optional" tolerates absent certificates, never invalid ones.
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Optional);
        let client = client_config(Some((&pki.rogue_cert, &pki.rogue_key)));
        assert!(handshake(server, client).is_err());
    }

    #[test]
    fn off_accepts_connection_without_certificate() {
        let pki = Pki::new();
        let server = pki.server(FrontendClientAuthMode::Off);
        let client = client_config(None);
        handshake(server, client).unwrap();
    }

    // ── Revocation ────────────────────────────────────────────────────────────

    /// A certificate the gateway CA revoked fails the handshake; one it did
    /// not, and one from another CA in the same bundle, still pass.
    #[test]
    fn a_revoked_client_certificate_is_refused_at_the_handshake() {
        use dicom_gateway::pki::{ClientCertRequest, GatewayCa, KeyType};

        let pki = Pki::new();
        let dir = pki.server_cert.parent().unwrap();
        let ca = GatewayCa::create("test").unwrap();
        let req = |aet: &str| ClientCertRequest { ae_title: aet.into(), validity_days: 1, ..Default::default() };
        let revoked = ca.issue_client(&req("CT1"), KeyType::EcdsaP256).unwrap();
        let kept = ca.issue_client(&req("CT2"), KeyType::EcdsaP256).unwrap();

        let bundle = dir.join("bundle.pem");
        let operator_ca = std::fs::read_to_string(&pki.client_ca).unwrap();
        std::fs::write(&bundle, format!("{operator_ca}{}", ca.cert_pem())).unwrap();
        let crl = dir.join("crl.pem");
        std::fs::write(&crl, ca.crl(None, &[&revoked.serial]).unwrap()).unwrap();

        let write_pair = |name: &str, issued: &dicom_gateway::pki::IssuedCert| {
            let cert = dir.join(format!("{name}.pem"));
            let key = dir.join(format!("{name}.key"));
            std::fs::write(&cert, &issued.cert_pem).unwrap();
            std::fs::write(&key, issued.key_pem.as_deref().unwrap()).unwrap();
            (cert, key)
        };
        let server = || {
            build_server_tls(
                &pki.server_cert,
                &pki.server_key,
                &TLS13_ONLY,
                FrontendClientAuthMode::Required,
                Some(&bundle),
                Some(&crl),
            )
            .unwrap()
        };

        let (cert, key) = write_pair("revoked", &revoked);
        assert!(handshake(server(), client_config(Some((&cert, &key)))).is_err());
        let (cert, key) = write_pair("kept", &kept);
        handshake(server(), client_config(Some((&cert, &key)))).unwrap();
        handshake(server(), client_config(Some((&pki.client_cert, &pki.client_key))))
            .expect("the operator CA's client has no CRL and is still accepted");
    }

    // ── Builder errors ────────────────────────────────────────────────────────

    #[test]
    fn client_auth_without_ca_path_is_an_error() {
        let pki = Pki::new();
        let err = build_server_tls(
            &pki.server_cert,
            &pki.server_key,
            &TLS13_ONLY,
            FrontendClientAuthMode::Required,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("tls_client_ca"), "{err}");
    }

    #[test]
    fn missing_ca_file_is_an_error() {
        let pki = Pki::new();
        assert!(build_server_tls(
            &pki.server_cert,
            &pki.server_key,
            &TLS13_ONLY,
            FrontendClientAuthMode::Required,
            Some(Path::new("/nonexistent/ca.pem")),
            None,
        )
        .is_err());
    }

    #[test]
    fn ca_file_without_certificates_is_an_error() {
        let pki = Pki::new();
        let empty = pki.server_cert.parent().unwrap().join("empty-ca.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        let err = build_server_tls(
            &pki.server_cert,
            &pki.server_key,
            &TLS13_ONLY,
            FrontendClientAuthMode::Required,
            Some(&empty),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("No certificates"), "{err}");
    }

    // ── for_listener resolution ───────────────────────────────────────────────

    fn frontend(pki: &Pki) -> FrontendConfig {
        FrontendConfig {
            tls_cert: Some(pki.server_cert.clone()),
            tls_key: Some(pki.server_key.clone()),
            tls_client_ca: Some(pki.client_ca.clone()),
            ..Default::default()
        }
    }

    #[test]
    fn for_listener_resolves_per_listener_modes() {
        let pki = Pki::new();
        let mut fe = frontend(&pki);
        fe.tls_client_auth_dimse = FrontendClientAuthMode::Required;

        match for_listener(&fe, FrontendListener::Dimse).unwrap() {
            ServerTls::Enabled { client_auth, .. } => {
                assert_eq!(client_auth, FrontendClientAuthMode::Required)
            }
            _ => panic!("expected TLS enabled for DIMSE"),
        }
        match for_listener(&fe, FrontendListener::DicomWeb).unwrap() {
            ServerTls::Enabled { client_auth, .. } => {
                assert_eq!(client_auth, FrontendClientAuthMode::Off)
            }
            _ => panic!("expected TLS enabled for DICOMWeb"),
        }
    }

    #[test]
    fn for_listener_fails_closed_when_client_auth_set_but_tls_disabled() {
        let pki = Pki::new();
        let mut fe = frontend(&pki);
        fe.tls_dimse_enabled = Some(false);
        fe.tls_client_auth_dimse = FrontendClientAuthMode::Required;
        assert!(for_listener(&fe, FrontendListener::Dimse).is_err());
    }

    #[test]
    fn for_listener_fails_closed_when_client_auth_set_but_material_missing() {
        // Without client auth this falls back to plaintext; with it, the
        // fallback would silently drop authentication, so it must error.
        let fe = FrontendConfig {
            tls_dicomweb_enabled: Some(true),
            tls_client_auth_dicomweb: FrontendClientAuthMode::Required,
            ..Default::default()
        };
        assert!(for_listener(&fe, FrontendListener::DicomWeb).is_err());
    }

    #[test]
    fn for_listener_keeps_plaintext_fallback_without_client_auth() {
        let fe = FrontendConfig {
            tls_dicomweb_enabled: Some(true),
            ..Default::default()
        };
        assert!(matches!(
            for_listener(&fe, FrontendListener::DicomWeb).unwrap(),
            ServerTls::MaterialMissing
        ));
        assert!(matches!(
            for_listener(&FrontendConfig::default(), FrontendListener::Dimse).unwrap(),
            ServerTls::Disabled
        ));
    }
}
