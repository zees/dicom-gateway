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
//! Certificates the gateway makes itself: self-signed pairs for the frontend
//! and admin listeners, and the gateway CA that issues client certificates.
//!
//! A gateway on a closed network still has to speak TLS, and there is often no
//! CA to ask. Generating the pair from the tray keeps that case from becoming
//! a detour through `openssl` incantations.
//!
//! The gateway CA (plan 31) goes one step further: one CA per instance, kept
//! next to the configuration, issues the certificate each onboarded client
//! presents, can issue the frontend's own server certificate, and signs the
//! CRL that revokes a removed client.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use sha2::Digest;
use x509_parser::prelude::{parse_x509_certificate, parse_x509_crl, FromDer};

use crate::config::{base_dir, instance_name, PkiConfig};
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
    let params = server_params(details)?;
    // Named, not rcgen's default: that changed from P-256 to P-384 in 0.14.11.
    let signing_key = KeyType::EcdsaP256.generate()?;
    let cert = params
        .self_signed(&signing_key)
        .map_err(|e| format!("could not build certificate: {e}"))?;

    Ok((cert.pem(), signing_key.serialize_pem()))
}

/// The parameters of a server certificate described by `details`, whoever
/// signs it.
fn server_params(details: &CertDetails) -> Result<rcgen::CertificateParams, String> {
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
    Ok(params)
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

// ── Gateway CA ────────────────────────────────────────────────────────────────

/// How long the gateway CA is valid. Long, because renewing it means handing
/// every client new material.
const CA_VALIDITY_DAYS: i64 = 3650;

/// Default validity of a client certificate, and of a token issued without one.
pub const DEFAULT_CLIENT_VALIDITY_DAYS: u32 = 365;

/// How far into the past a new certificate's validity starts, so a client
/// whose clock runs slightly behind does not see it as not yet valid.
const BACKDATE_MINUTES: i64 = 5;

/// Where an instance keeps its CA, its CRL and the client CA bundle.
///
/// Per instance rather than per folder: several instances routinely share one
/// deployment folder, and one CA each keeps a client of one from being trusted
/// by the others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkiPaths {
    pub dir: PathBuf,
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub crl: PathBuf,
    /// Operator CA + gateway CA, written when `[frontend] tls_client_ca`
    /// already named a CA of the operator's when the first client was issued.
    pub client_ca_bundle: PathBuf,
}

impl PkiPaths {
    /// The paths for the instance configured at `config_path`. `pki` must have
    /// been through [`crate::config::resolve_paths`], as every parsed
    /// configuration has.
    pub fn of(config_path: &Path, pki: &PkiConfig) -> Self {
        let dir = base_dir(config_path).join("pki").join(instance_name(config_path));
        Self {
            ca_cert: pki.ca_cert.clone().unwrap_or_else(|| dir.join("ca.pem")),
            ca_key: pki.ca_key.clone().unwrap_or_else(|| dir.join("ca.key")),
            crl: pki.crl.clone().unwrap_or_else(|| dir.join("crl.pem")),
            client_ca_bundle: dir.join("client-ca-bundle.pem"),
            dir,
        }
    }

    /// Whether `path` is the gateway CA or the bundle holding it: a CA the
    /// admin UI must never verify operators against.
    pub fn holds_gateway_ca(&self, path: &Path) -> bool {
        same_file(path, &self.ca_cert) || same_file(path, &self.client_ca_bundle)
    }
}

/// Compare two paths as files, falling back to the text when either does not
/// exist yet.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Key algorithm of a certificate the gateway generates the key for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyType {
    /// ECDSA P-256: small, fast, and what the CA itself uses.
    #[default]
    EcdsaP256,
    /// RSA 2048, for toolkits that cannot do ECDSA.
    Rsa2048,
}

impl KeyType {
    pub const ALL: [KeyType; 2] = [KeyType::EcdsaP256, KeyType::Rsa2048];

    pub fn id(self) -> &'static str {
        match self {
            KeyType::EcdsaP256 => "p256",
            KeyType::Rsa2048 => "rsa2048",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            KeyType::EcdsaP256 => "ECDSA P-256",
            KeyType::Rsa2048 => "RSA 2048",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    fn generate(self) -> Result<rcgen::KeyPair, String> {
        let alg = match self {
            KeyType::EcdsaP256 => &rcgen::PKCS_ECDSA_P256_SHA256,
            KeyType::Rsa2048 => &rcgen::PKCS_RSA_SHA256,
        };
        rcgen::KeyPair::generate_for(alg).map_err(|e| format!("could not generate a {} key: {e}", self.label()))
    }
}

/// What a client certificate is issued for.
#[derive(Debug, Clone, Default)]
pub struct ClientCertRequest {
    /// Becomes the subject CN, which identity binding compares with the token.
    pub ae_title: String,
    pub dns_sans: Vec<String>,
    pub ip_sans: Vec<IpAddr>,
    pub validity_days: u32,
}

impl ClientCertRequest {
    /// Sort a host field into a DNS or an IP subject alternative name.
    pub fn add_san(&mut self, host: &str) {
        let host = host.trim();
        if host.is_empty() {
            return;
        }
        match host.parse::<IpAddr>() {
            Ok(ip) => self.ip_sans.push(ip),
            Err(_) => self.dns_sans.push(host.to_string()),
        }
    }
}

/// A certificate the gateway CA has just issued.
#[derive(Debug, Clone)]
pub struct IssuedCert {
    pub cert_pem: String,
    /// The private key, PKCS#8 PEM — `None` when it was signed from a CSR and
    /// the key never left the client.
    pub key_pem: Option<String>,
    /// Serial number, lower-case hex.
    pub serial: String,
    /// SHA-256 of the DER certificate, lower-case hex.
    pub fingerprint: String,
    pub not_after: time::OffsetDateTime,
    /// Label of the subject key's algorithm, for the page and `connection.txt`.
    pub key_label: String,
}

/// The gateway's certificate authority: its certificate and signing key.
pub struct GatewayCa {
    cert_pem: String,
    cert_der: Vec<u8>,
    key_pem: String,
}

impl std::fmt::Debug for GatewayCa {
    // Never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayCa").field("subject", &self.subject()).finish_non_exhaustive()
    }
}

impl GatewayCa {
    /// Make a new CA in memory. `name` goes into its subject, so a client that
    /// lists its trusted CAs shows which gateway this one belongs to.
    pub fn create(name: &str) -> Result<Self, String> {
        let key = KeyType::EcdsaP256.generate()?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
            .map_err(|e| format!("could not build CA parameters: {e}"))?;
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let mut dn = rcgen::DistinguishedName::new();
        dn.push(rcgen::DnType::CommonName, format!("{} DICOM Gateway CA", name.trim()));
        dn.push(rcgen::DnType::OrganizationName, "DICOM Gateway");
        params.distinguished_name = dn;
        params.serial_number = Some(random_serial());
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::minutes(BACKDATE_MINUTES);
        params.not_after = now + time::Duration::days(CA_VALIDITY_DAYS);
        let cert = params
            .self_signed(&key)
            .map_err(|e| format!("could not sign the CA certificate: {e}"))?;
        Ok(Self {
            cert_pem: cert.pem(),
            cert_der: cert.der().to_vec(),
            key_pem: key.serialize_pem(),
        })
    }

    /// Read the CA from its two files, or `None` when the certificate does not
    /// exist yet.
    pub fn load(paths: &PkiPaths) -> Result<Option<Self>, String> {
        if !paths.ca_cert.exists() {
            return Ok(None);
        }
        let cert_pem = std::fs::read_to_string(&paths.ca_cert)
            .map_err(|e| format!("cannot read {}: {e}", paths.ca_cert.display()))?;
        let key_pem = std::fs::read_to_string(&paths.ca_key)
            .map_err(|e| format!("cannot read the CA key {}: {e}", paths.ca_key.display()))?;
        let cert_der = first_cert_der(&cert_pem)
            .ok_or_else(|| format!("{} holds no certificate", paths.ca_cert.display()))?;
        rcgen::KeyPair::from_pem(&key_pem)
            .map_err(|e| format!("{} is not a usable key: {e}", paths.ca_key.display()))?;
        Ok(Some(Self { cert_pem, cert_der, key_pem }))
    }

    /// Load the CA, or create and write it when there is none. The flag says
    /// whether it was created now.
    ///
    /// An existing CA is never overwritten: every client issued so far trusts
    /// exactly this one.
    pub fn ensure(paths: &PkiPaths, name: &str) -> Result<(Self, bool), String> {
        if let Some(ca) = Self::load(paths)? {
            return Ok((ca, false));
        }
        if paths.ca_key.exists() {
            return Err(format!(
                "{} exists without {}; restore the certificate or remove the key",
                paths.ca_key.display(),
                paths.ca_cert.display()
            ));
        }
        let ca = Self::create(name)?;
        for dir in [paths.ca_cert.parent(), paths.ca_key.parent()].into_iter().flatten() {
            std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        write_private(&paths.ca_key, &ca.key_pem)?;
        std::fs::write(&paths.ca_cert, &ca.cert_pem)
            .map_err(|e| format!("cannot write {}: {e}", paths.ca_cert.display()))?;
        Ok((ca, true))
    }

    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// The CA's subject, as text.
    pub fn subject(&self) -> String {
        parse_x509_certificate(&self.cert_der)
            .map(|(_, c)| c.subject().to_string())
            .unwrap_or_default()
    }

    fn key(&self) -> Result<rcgen::KeyPair, String> {
        rcgen::KeyPair::from_pem(&self.key_pem).map_err(|e| format!("the CA key is not usable: {e}"))
    }

    fn with_issuer<T>(
        &self,
        f: impl FnOnce(&rcgen::Issuer<'_, &rcgen::KeyPair>) -> Result<T, String>,
    ) -> Result<T, String> {
        let key = self.key()?;
        let issuer = rcgen::Issuer::from_ca_cert_der(&self.cert_der.clone().into(), &key)
            .map_err(|e| format!("the CA certificate is not usable: {e}"))?;
        f(&issuer)
    }

    /// Issue a client certificate for a key generated here.
    pub fn issue_client(&self, req: &ClientCertRequest, key_type: KeyType) -> Result<IssuedCert, String> {
        let key = key_type.generate()?;
        let params = client_params(req)?;
        let cert = self.with_issuer(|issuer| {
            params.signed_by(&key, issuer).map_err(|e| format!("could not sign the certificate: {e}"))
        })?;
        Ok(issued(&cert, Some(key.serialize_pem()), params.not_after, key_type.label().to_string()))
    }

    /// Sign a client's certificate signing request.
    ///
    /// Only the request's public key is used. Its subject and extensions are
    /// ignored: the certificate names the AE title, carries the SANs from the
    /// form and is good for client authentication only, whatever was asked for.
    pub fn sign_csr(&self, csr_pem: &str, req: &ClientCertRequest) -> Result<IssuedCert, String> {
        let (spki, key_label) = checked_csr_key(csr_pem)?;
        let params = client_params(req)?;
        let cert = self.with_issuer(|issuer| {
            params.signed_by(&spki, issuer).map_err(|e| format!("could not sign the certificate: {e}"))
        })?;
        Ok(issued(&cert, None, params.not_after, key_label))
    }

    /// Issue the frontend's server certificate. The certificate PEM is the
    /// chain — the leaf, then this CA — so a client that trusts `ca.pem`
    /// validates it without being handed anything else.
    pub fn issue_server(&self, details: &CertDetails) -> Result<(String, String), String> {
        let mut params = server_params(details)?;
        params.serial_number = Some(random_serial());
        params.use_authority_key_identifier_extension = true;
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::DigitalSignature,
            rcgen::KeyUsagePurpose::KeyEncipherment,
        ];
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let key = KeyType::EcdsaP256.generate()?;
        let cert = self.with_issuer(|issuer| {
            params.signed_by(&key, issuer).map_err(|e| format!("could not sign the certificate: {e}"))
        })?;
        Ok((format!("{}{}", cert.pem(), self.cert_pem), key.serialize_pem()))
    }

    /// A CRL listing everything `existing` lists plus `revoke` (serials in
    /// hex), signed now. Serials already listed are not listed twice.
    pub fn crl(&self, existing: Option<&str>, revoke: &[&str]) -> Result<String, String> {
        let mut revoked = match existing {
            Some(pem) => revoked_serials(pem)?,
            None => Vec::new(),
        };
        let now = time::OffsetDateTime::now_utc();
        for serial in revoke {
            let bytes = hex::decode(serial.trim())
                .map_err(|_| format!("{serial} is not a hexadecimal serial number"))?;
            if !revoked.iter().any(|(s, _)| *s == bytes) {
                revoked.push((bytes, now));
            }
        }
        let params = rcgen::CertificateRevocationListParams {
            this_update: now,
            // Not enforced by the gateway; a year is what a client that does
            // check will see.
            next_update: now + time::Duration::days(365),
            crl_number: rcgen::SerialNumber::from(now.unix_timestamp().to_be_bytes().to_vec()),
            issuing_distribution_point: None,
            revoked_certs: revoked
                .into_iter()
                .map(|(serial, when)| rcgen::RevokedCertParams {
                    serial_number: rcgen::SerialNumber::from(serial),
                    revocation_time: when,
                    reason_code: Some(rcgen::RevocationReason::CessationOfOperation),
                    invalidity_date: None,
                })
                .collect(),
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        self.with_issuer(|issuer| {
            params
                .signed_by(issuer)
                .and_then(|crl| crl.pem())
                .map_err(|e| format!("could not sign the CRL: {e}"))
        })
    }
}

/// The serials a CRL lists, with their revocation times.
pub fn revoked_serials(crl_pem: &str) -> Result<Vec<(Vec<u8>, time::OffsetDateTime)>, String> {
    let der = rustls_pemfile::crls(&mut crl_pem.as_bytes())
        .next()
        .ok_or("the CRL file holds no CRL")?
        .map_err(|e| format!("the CRL file is not valid PEM: {e}"))?;
    let (_, crl) = parse_x509_crl(&der).map_err(|e| format!("the CRL cannot be parsed: {e}"))?;
    Ok(crl
        .iter_revoked_certificates()
        .map(|rc| (rc.raw_serial().to_vec(), rc.revocation_date.to_datetime()))
        .collect())
}

/// Parameters shared by every client certificate.
fn client_params(req: &ClientCertRequest) -> Result<rcgen::CertificateParams, String> {
    let ae_title = req.ae_title.trim();
    if ae_title.is_empty() {
        return Err("a client certificate needs an AE title".to_string());
    }
    let mut params = rcgen::CertificateParams::new(req.dns_sans.clone())
        .map_err(|e| format!("invalid subject alternative name: {e}"))?;
    for ip in &req.ip_sans {
        params.subject_alt_names.push(rcgen::SanType::IpAddress(*ip));
    }
    let mut dn = rcgen::DistinguishedName::new();
    dn.push(rcgen::DnType::CommonName, ae_title);
    params.distinguished_name = dn;
    params.serial_number = Some(random_serial());
    params.is_ca = rcgen::IsCa::ExplicitNoCa;
    params.use_authority_key_identifier_extension = true;
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(BACKDATE_MINUTES);
    let days = if req.validity_days == 0 { DEFAULT_CLIENT_VALIDITY_DAYS } else { req.validity_days };
    params.not_after = now + time::Duration::days(i64::from(days));
    Ok(params)
}

fn issued(
    cert: &rcgen::Certificate,
    key_pem: Option<String>,
    not_after: time::OffsetDateTime,
    key_label: String,
) -> IssuedCert {
    let der = cert.der();
    let serial = parse_x509_certificate(der)
        .map(|(_, c)| hex::encode(c.raw_serial()))
        .unwrap_or_default();
    IssuedCert {
        cert_pem: cert.pem(),
        key_pem,
        serial,
        fingerprint: hex::encode(sha2::Sha256::digest(der)),
        not_after,
        key_label,
    }
}

/// The public key of a CSR whose signature holds and whose key is one the
/// gateway accepts: ECDSA P-256 or P-384, or RSA of at least 2048 bits.
fn checked_csr_key(csr_pem: &str) -> Result<(rcgen::SubjectPublicKeyInfo, String), String> {
    let der = match rustls_pemfile::read_one(&mut csr_pem.trim().as_bytes()) {
        Ok(Some(rustls_pemfile::Item::Csr(der))) => der,
        Ok(_) => return Err("this is not a PEM certificate signing request (BEGIN CERTIFICATE REQUEST)".to_string()),
        Err(e) => return Err(format!("the CSR is not valid PEM: {e}")),
    };
    let (_, csr) = x509_parser::certification_request::X509CertificationRequest::from_der(&der)
        .map_err(|e| format!("the CSR cannot be parsed: {e}"))?;
    csr.verify_signature()
        .map_err(|_| "the CSR's signature does not verify".to_string())?;

    let spki = &csr.certification_request_info.subject_pki;
    let label = match spki.parsed() {
        Ok(x509_parser::public_key::PublicKey::RSA(rsa)) => {
            let bits = rsa.key_size();
            if bits < 2048 {
                return Err(format!("the CSR's RSA key has {bits} bits; at least 2048 are required"));
            }
            format!("RSA {bits}")
        }
        Ok(x509_parser::public_key::PublicKey::EC(_)) => {
            let curve = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.as_oid().ok())
                .map(|oid| oid.to_id_string())
                .unwrap_or_default();
            match curve.as_str() {
                "1.2.840.10045.3.1.7" => "ECDSA P-256".to_string(),
                "1.3.132.0.34" => "ECDSA P-384".to_string(),
                other => return Err(format!("the CSR's EC curve {other} is not accepted; use P-256 or P-384")),
            }
        }
        _ => return Err("the CSR's key type is not accepted; use ECDSA P-256, P-384 or RSA 2048+".to_string()),
    };
    let key = rcgen::SubjectPublicKeyInfo::from_der(spki.raw)
        .map_err(|e| format!("the CSR's public key is not usable: {e}"))?;
    Ok((key, label))
}

/// A positive 16-byte serial.
fn random_serial() -> rcgen::SerialNumber {
    let mut bytes: [u8; 16] = rand::random();
    // Positive, and never a leading zero byte DER would strip.
    bytes[0] = (bytes[0] & 0x7f) | 0x01;
    rcgen::SerialNumber::from_slice(&bytes)
}

fn first_cert_der(pem: &str) -> Option<Vec<u8>> {
    rustls_pemfile::certs(&mut pem.as_bytes()).next()?.ok().map(|c| c.to_vec())
}

/// Write a file only its owner can read, where the platform lets us say so.
pub fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options
        .open(path)
        .and_then(|mut f| f.write_all(contents.as_bytes()).and_then(|()| f.sync_all()))
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// A PKCS#12 file holding a generated key, its certificate and the CA, for
/// clients (browsers, Windows) that import one file.
pub fn pkcs12(cert_pem: &str, key_pem: &str, ca_pem: &str, password: &str) -> Result<Vec<u8>, String> {
    let leaf = first_cert_der(cert_pem).ok_or("no certificate to package")?;
    let ca = first_cert_der(ca_pem).ok_or("no CA certificate to package")?;
    let key = match rustls_pemfile::private_key(&mut key_pem.as_bytes()) {
        Ok(Some(rustls::pki_types::PrivateKeyDer::Pkcs8(der))) => der.secret_pkcs8_der().to_vec(),
        _ => return Err("the key is not PKCS#8".to_string()),
    };
    let key = p12_keystore::PrivateKey::from_der(&key).map_err(|e| format!("cannot package the key: {e}"))?;
    let chain = [leaf.as_slice(), ca.as_slice()]
        .into_iter()
        .map(p12_keystore::Certificate::from_der)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot package the certificate: {e}"))?;
    let local_key_id = p12_keystore::LocalKeyId(sha2::Sha256::digest(&leaf)[..20].to_vec());
    let mut store = p12_keystore::KeyStore::new();
    store.add_entry(
        "client",
        p12_keystore::KeyStoreEntry::PrivateKeyChain(p12_keystore::PrivateKeyChain::new(local_key_id, key, chain)),
    );
    store
        .writer(password)
        .write()
        .map_err(|e| format!("cannot write the PKCS#12 file: {e}"))
}

/// A password for a PKCS#12 file: 20 characters that cannot be misread when
/// typed from the screen.
pub fn random_password() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";
    let bytes: [u8; 20] = rand::random();
    bytes.iter().map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char).collect()
}

/// The subject distinguished name of a DER certificate, as text
/// (`CN=gateway, O=Example`).
pub fn subject(der: &[u8]) -> Option<String> {
    let (_, cert) = parse_x509_certificate(der).ok()?;
    Some(cert.subject().to_string())
}

/// The subject common name of a DER certificate.
pub fn common_name(der: &[u8]) -> Option<String> {
    let (_, cert) = parse_x509_certificate(der).ok()?;
    cert.subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .map(str::to_string)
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

    // ── Gateway CA ────────────────────────────────────────────────────────────

    use rustls::pki_types::{CertificateDer, CertificateRevocationListDer, UnixTime};
    use rustls::server::WebPkiClientVerifier;
    use std::sync::Arc;

    fn der_of(pem: &str) -> CertificateDer<'static> {
        CertificateDer::from(parse(pem))
    }

    /// Verify `cert_pem` the way the frontend does: against `ca`, with `crl`.
    fn verify(ca: &GatewayCa, cert_pem: &str, crl: Option<&str>) -> Result<(), rustls::Error> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der_of(ca.cert_pem())).unwrap();
        let mut builder = WebPkiClientVerifier::builder(Arc::new(roots));
        if let Some(crl) = crl {
            let crls: Vec<CertificateRevocationListDer<'static>> = rustls_pemfile::crls(&mut crl.as_bytes())
                .collect::<Result<_, _>>()
                .unwrap();
            builder = builder
                .with_crls(crls)
                .only_check_end_entity_revocation()
                .allow_unknown_revocation_status();
        }
        let verifier = builder.build().unwrap();
        verifier
            .verify_client_cert(&der_of(cert_pem), &[], UnixTime::now())
            .map(|_| ())
    }

    fn request(ae_title: &str) -> ClientCertRequest {
        let mut req = ClientCertRequest {
            ae_title: ae_title.into(),
            validity_days: 30,
            ..Default::default()
        };
        req.add_san("ct1.example.org");
        req.add_san("10.0.0.9");
        req
    }

    fn subject_and_sans(cert_pem: &str) -> (String, Vec<String>, bool) {
        let der = parse(cert_pem);
        let (_, cert) = parse_x509_certificate(&der).unwrap();
        let sans = cert
            .extensions()
            .iter()
            .filter_map(|e| match e.parsed_extension() {
                ParsedExtension::SubjectAlternativeName(san) => Some(san),
                _ => None,
            })
            .flat_map(|san| san.general_names.iter())
            .map(|n| format!("{n:?}"))
            .collect();
        let client_auth_only = cert
            .extended_key_usage()
            .ok()
            .flatten()
            .is_some_and(|eku| eku.value.client_auth && !eku.value.server_auth);
        (cert.subject().to_string(), sans, client_auth_only)
    }

    #[test]
    fn an_issued_client_certificate_verifies_against_the_ca() {
        let ca = GatewayCa::create("Test").unwrap();
        let issued = ca.issue_client(&request("CT1"), KeyType::EcdsaP256).unwrap();
        verify(&ca, &issued.cert_pem, None).expect("accepted");

        let (subject, sans, client_auth_only) = subject_and_sans(&issued.cert_pem);
        assert_eq!(subject, "CN=CT1");
        assert!(sans.iter().any(|s| s.contains("ct1.example.org")), "{sans:?}");
        assert!(sans.iter().any(|s| s.contains("[10, 0, 0, 9]")), "{sans:?}");
        assert!(client_auth_only);
        assert_eq!(common_name(&parse(&issued.cert_pem)).as_deref(), Some("CT1"));
        assert!(issued.key_pem.unwrap().contains("PRIVATE KEY"));
        assert_eq!(issued.fingerprint.len(), 64);
    }

    #[test]
    fn a_certificate_from_another_ca_is_not_accepted() {
        let ca = GatewayCa::create("Test").unwrap();
        let other = GatewayCa::create("Other").unwrap();
        let issued = other.issue_client(&request("CT1"), KeyType::EcdsaP256).unwrap();
        assert!(verify(&ca, &issued.cert_pem, None).is_err());
    }

    #[test]
    fn a_revoked_certificate_is_refused_and_the_others_still_pass() {
        let ca = GatewayCa::create("Test").unwrap();
        let revoked = ca.issue_client(&request("CT1"), KeyType::EcdsaP256).unwrap();
        let kept = ca.issue_client(&request("CT2"), KeyType::EcdsaP256).unwrap();

        let empty = ca.crl(None, &[]).unwrap();
        verify(&ca, &revoked.cert_pem, Some(&empty)).expect("an empty CRL revokes nothing");

        let crl = ca.crl(Some(&empty), &[&revoked.serial]).unwrap();
        let err = verify(&ca, &revoked.cert_pem, Some(&crl)).unwrap_err();
        assert!(format!("{err:?}").contains("Revoked"), "{err:?}");
        verify(&ca, &kept.cert_pem, Some(&crl)).expect("not revoked");

        // Revoking again, or something else, keeps what was listed.
        let crl = ca.crl(Some(&crl), &[&revoked.serial, &kept.serial]).unwrap();
        assert_eq!(revoked_serials(&crl).unwrap().len(), 2);
    }

    /// A CRL speaks for its issuer only: an operator CA's client stays valid
    /// next to a gateway CA CRL.
    #[test]
    fn a_crl_does_not_refuse_certificates_of_another_ca() {
        let ca = GatewayCa::create("Test").unwrap();
        let operator = GatewayCa::create("Operator").unwrap();
        let theirs = operator.issue_client(&request("OLD1"), KeyType::EcdsaP256).unwrap();
        let crl = ca.crl(None, &[]).unwrap();
        verify(&operator, &theirs.cert_pem, Some(&crl)).expect("unknown revocation status allowed");
    }

    #[test]
    fn rsa_keys_can_be_generated_for_old_toolkits() {
        let ca = GatewayCa::create("Test").unwrap();
        let issued = ca.issue_client(&request("OLDPACS"), KeyType::Rsa2048).unwrap();
        verify(&ca, &issued.cert_pem, None).expect("accepted");
        assert_eq!(issued.key_label, "RSA 2048");
        let der = parse(&issued.cert_pem);
        let (_, cert) = parse_x509_certificate(&der).unwrap();
        match cert.public_key().parsed().unwrap() {
            x509_parser::public_key::PublicKey::RSA(rsa) => assert_eq!(rsa.key_size(), 2048),
            other => panic!("not RSA: {other:?}"),
        }
    }

    #[test]
    fn a_csr_keeps_its_key_but_not_its_subject_or_extensions() {
        let ca = GatewayCa::create("Test").unwrap();
        let key = KeyType::EcdsaP256.generate().unwrap();
        let mut asked = rcgen::CertificateParams::new(vec!["evil.example.org".to_string()]).unwrap();
        asked.distinguished_name.push(rcgen::DnType::CommonName, "ADMIN");
        asked.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        asked.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let csr = asked.serialize_request(&key).unwrap().pem().unwrap();

        let issued = ca.sign_csr(&csr, &request("CT2")).unwrap();
        assert!(issued.key_pem.is_none());
        assert_eq!(issued.key_label, "ECDSA P-256");
        let (subject, sans, client_auth_only) = subject_and_sans(&issued.cert_pem);
        assert_eq!(subject, "CN=CT2");
        assert!(!sans.iter().any(|s| s.contains("evil")), "{sans:?}");
        assert!(client_auth_only);
        let der = parse(&issued.cert_pem);
        let (_, cert) = parse_x509_certificate(&der).unwrap();
        assert!(!cert.is_ca());
        assert_eq!(cert.public_key().raw, rcgen::PublicKeyData::subject_public_key_info(&key).as_slice());
        verify(&ca, &issued.cert_pem, None).expect("accepted");
    }

    #[test]
    fn a_csr_with_an_unaccepted_key_or_a_bad_signature_is_refused() {
        let ca = GatewayCa::create("Test").unwrap();

        let ed = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let csr = rcgen::CertificateParams::new(Vec::<String>::new())
            .unwrap()
            .serialize_request(&ed)
            .unwrap()
            .pem()
            .unwrap();
        let err = ca.sign_csr(&csr, &request("CT3")).unwrap_err();
        assert!(err.contains("not accepted"), "{err}");

        // Flip one byte of the signed content: the signature must fail.
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(rcgen::DnType::CommonName, "AAAA");
        let mut der = params.serialize_request(&key).unwrap().der().to_vec();
        let at = der.windows(4).position(|w| w == b"AAAA").unwrap();
        der[at] = b'B';
        let tampered = format!(
            "-----BEGIN CERTIFICATE REQUEST-----\n{}\n-----END CERTIFICATE REQUEST-----\n",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &der)
        );
        let err = ca.sign_csr(&tampered, &request("CT3")).unwrap_err();
        assert!(err.contains("signature"), "{err}");

        assert!(ca.sign_csr("not a csr", &request("CT3")).is_err());
    }

    #[test]
    fn a_server_certificate_from_the_ca_chains_to_it() {
        let ca = GatewayCa::create("Test").unwrap();
        let (chain, key) = ca
            .issue_server(&CertDetails {
                common_name: "gw.example.org".into(),
                san_dns_csv: "gw.example.org".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(key.contains("PRIVATE KEY"));
        let certs: Vec<_> = rustls_pemfile::certs(&mut chain.as_bytes()).collect::<Result<_, _>>().unwrap();
        assert_eq!(certs.len(), 2, "leaf and CA");
        assert_eq!(certs[1].as_ref(), ca.cert_der());

        let mut roots = rustls::RootCertStore::empty();
        roots.add(der_of(ca.cert_pem())).unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder(Arc::new(roots)).build().unwrap();
        use rustls::client::danger::ServerCertVerifier;
        verifier
            .verify_server_cert(
                &certs[0],
                &[],
                &rustls::pki_types::ServerName::try_from("gw.example.org").unwrap(),
                &[],
                UnixTime::now(),
            )
            .expect("a client trusting ca.pem accepts it");
    }

    #[test]
    fn the_ca_is_created_once_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("archive.toml");
        let paths = PkiPaths::of(&config, &PkiConfig::default());
        assert_eq!(paths.ca_cert, dir.path().join("pki/archive/ca.pem"));

        let (first, created) = GatewayCa::ensure(&paths, "archive").unwrap();
        assert!(created);
        let (second, created) = GatewayCa::ensure(&paths, "archive").unwrap();
        assert!(!created);
        assert_eq!(first.cert_pem(), second.cert_pem());
        assert!(first.subject().contains("archive DICOM Gateway CA"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&paths.ca_key).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(paths.holds_gateway_ca(&paths.ca_cert));
        assert!(!paths.holds_gateway_ca(&dir.path().join("operator-ca.pem")));
    }

    #[test]
    fn a_pkcs12_file_holds_the_key_and_both_certificates() {
        let ca = GatewayCa::create("Test").unwrap();
        let issued = ca.issue_client(&request("CT1"), KeyType::EcdsaP256).unwrap();
        let password = random_password();
        assert_eq!(password.len(), 20);
        let p12 = pkcs12(&issued.cert_pem, issued.key_pem.as_deref().unwrap(), ca.cert_pem(), &password).unwrap();

        let store = p12_keystore::KeyStore::from_pkcs12(&p12, &password, p12_keystore::Pkcs12ImportPolicy::Relaxed)
            .expect("readable with the password");
        let (_, chain) = store.private_key_chain().expect("a key entry");
        assert_eq!(chain.certs().len(), 2);
        assert!(p12_keystore::KeyStore::from_pkcs12(&p12, "wrong", p12_keystore::Pkcs12ImportPolicy::Relaxed).is_err());
    }
}
