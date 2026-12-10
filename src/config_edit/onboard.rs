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
//! Client onboarding (plan 31): one client described once, everything it
//! needs issued together, and one download that carries it.
//!
//! A client is spread over four places in the configuration — its token in
//! `[[auth.clients]]`, its move destination, its allowed-caller entry and the
//! CORS origin of a browser client — joined by the AE title. Every function
//! here changes a [`ConfigDraft`] and returns the [`Bundle`] and the PKI files
//! to write; nothing is written to the configuration. The caller checks the
//! draft, writes the [`FileWrite`]s, saves the draft and only then hands out
//! the bundle, so a save that fails leaves no key or token anywhere.
//!
//! Every function validates first and changes the draft last: an error leaves
//! the draft as it was.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::config::aet_implied_port;
use crate::pki::{self, ClientCertRequest, GatewayCa, IssuedCert, KeyType, PkiPaths};

use super::draft::{AllowedCallerEdit, ClientAuthEdit, ConfigDraft, MoveDestEdit};
use super::{merge_csv_values, parse_csv_items};

/// Where the certificate's key comes from.
#[derive(Debug, Clone)]
pub enum KeySource {
    /// The gateway generates the key, puts it in the bundle and keeps no copy.
    Generate(KeyType),
    /// The client keeps its key; this is its PEM certificate signing request.
    Csr(String),
}

/// The C-MOVE destination to create for a client.
#[derive(Debug, Clone, Default)]
pub struct MoveDestForm {
    pub port: String,
    pub send_rs_url: String,
    pub max_associations: String,
    /// The client's own SCP speaks TLS.
    pub tls: bool,
    pub tls_server_name: String,
    pub tls_ca_cert: String,
}

/// Everything the "New client" form collects.
#[derive(Debug, Clone)]
pub struct OnboardForm {
    pub ae_title: String,
    pub description: String,
    /// Days; 0 means [`pki::DEFAULT_CLIENT_VALIDITY_DAYS`].
    pub validity_days: u32,
    pub key: KeySource,
    /// What `connection.txt` describes and which warnings apply.
    pub dimse: bool,
    pub dicomweb: bool,
    /// The client's IP address or host name.
    pub client_host: String,
    /// Put `client_host` into the certificate as a subject alternative name.
    pub san_from_host: bool,
    pub move_destination: Option<MoveDestForm>,
    /// Add an `[[archive.allowed_callers]]` entry.
    pub allowed_caller: bool,
    /// Restrict that entry to `client_host` too (an IP address).
    pub caller_ip_from_host: bool,
    /// A browser client's origin, added to `cors_allowed_origins`.
    pub browser_origin: String,
    /// The operator's consent to switching token authentication on, which
    /// makes every other client need a token as well.
    pub enable_auth: bool,
    /// Raise client-certificate authentication from `off` to `optional` on the
    /// listeners the client uses, so its certificate is actually checked.
    pub client_auth_optional: bool,
    /// How clients reach the gateway, for `connection.txt`.
    pub gateway_host: String,
}

impl Default for OnboardForm {
    fn default() -> Self {
        Self {
            ae_title: String::new(),
            description: String::new(),
            validity_days: pki::DEFAULT_CLIENT_VALIDITY_DAYS,
            key: KeySource::Generate(KeyType::EcdsaP256),
            dimse: true,
            dicomweb: false,
            client_host: String::new(),
            san_from_host: false,
            move_destination: None,
            allowed_caller: false,
            caller_ip_from_host: false,
            browser_origin: String::new(),
            enable_auth: false,
            client_auth_optional: false,
            gateway_host: String::new(),
        }
    }
}

/// What a per-client action issues anew.
#[derive(Debug, Clone)]
pub enum Reissue {
    /// A new token; the certificate stays.
    Token,
    /// A new certificate — the old one is revoked; the token stays.
    Certificate(KeySource),
    /// Both.
    Both(KeySource),
}

/// A file under the PKI folder to write before the configuration is saved.
#[derive(Debug, Clone)]
pub struct FileWrite {
    pub path: PathBuf,
    pub contents: String,
    /// A private key: written readable by its owner only.
    pub private: bool,
}

/// What one issuing action hands to the operator.
pub struct Bundle {
    pub ae_title: String,
    /// The ZIP, in memory. Holds a private key and a bearer token: it is never
    /// written to disk or logged.
    pub zip: Vec<u8>,
    pub file_name: String,
    /// The PKCS#12 password, shown once on the page; `None` without a
    /// generated key.
    pub p12_password: Option<String>,
    /// Serial of the certificate issued, if one was.
    pub serial: Option<String>,
    pub token_issued: bool,
}

impl std::fmt::Debug for Bundle {
    // Never the ZIP or the password: both are secrets.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bundle")
            .field("ae_title", &self.ae_title)
            .field("serial", &self.serial)
            .field("token_issued", &self.token_issued)
            .finish_non_exhaustive()
    }
}

/// The result of an issuing action: the bundle and the files to write first.
#[derive(Debug)]
pub struct Issued {
    pub bundle: Bundle,
    pub files: Vec<FileWrite>,
}

/// The gateway CA as onboarding uses it.
pub struct PkiContext<'a> {
    pub config_path: &'a Path,
    pub paths: &'a PkiPaths,
    pub ca: &'a GatewayCa,
    /// The instance's name, for `connection.txt`.
    pub gateway_name: &'a str,
}

// ── Validation ────────────────────────────────────────────────────────────────

/// Check an AE title the way the DICOM standard shapes one: 1 to 16
/// characters of the default repertoire, no backslash, no control characters.
pub fn check_ae_title(ae_title: &str) -> Result<(), String> {
    let t = ae_title.trim();
    if t.is_empty() {
        return Err("An AE title is required.".to_string());
    }
    if t.len() > 16 {
        return Err(format!("The AE title {t:?} is longer than 16 characters."));
    }
    if !t.chars().all(|c| c.is_ascii() && !c.is_ascii_control() && c != '\\') {
        return Err(format!(
            "The AE title {t:?} may only hold printable ASCII characters, and no backslash."
        ));
    }
    Ok(())
}

fn same_ae(a: &str, b: &str) -> bool {
    a.trim() == b.trim()
}

fn find_client(draft: &ConfigDraft, ae_title: &str) -> Option<usize> {
    draft
        .auth
        .clients
        .iter()
        .position(|c| same_ae(&c.ae_title, ae_title))
}

fn archive_backend(draft: &ConfigDraft) -> bool {
    draft.backend.mode == 0
}

fn dimse_frontend(draft: &ConfigDraft) -> bool {
    draft.frontend.mode == 0 || draft.frontend.mode == 2
}

fn dicomweb_frontend(draft: &ConfigDraft) -> bool {
    draft.frontend.mode == 1 || draft.frontend.mode == 2
}

/// What the page says about a client the form would create, before it is
/// created (Decision 13).
pub fn warnings(draft: &ConfigDraft, dimse: bool, dicomweb: bool) -> Vec<String> {
    let mut out = Vec::new();
    let client_auth = |i: usize| super::draft::FRONTEND_CLIENT_AUTH_MODES[i.min(2)];

    if !draft.auth.enabled {
        out.push(
            "Token authentication is off. Creating a client switches it on, and every \
             other client then needs a token too."
                .to_string(),
        );
    }
    if dimse && dimse_frontend(draft) {
        if !draft.frontend.tls_dimse_enabled {
            out.push("TLS is off on the DIMSE listener: the client's certificate is not checked there.".to_string());
        } else if draft.frontend.tls_client_auth_dimse == 0 {
            out.push(format!(
                "Client certificates are {} on the DIMSE listener: the certificate is not checked. \
                 Tick \"Set client certificates to optional\" to change that.",
                client_auth(draft.frontend.tls_client_auth_dimse)
            ));
        }
    }
    if dicomweb && dicomweb_frontend(draft) {
        if !draft.frontend.tls_dicomweb_enabled {
            out.push("TLS is off on the DICOMweb listener: the client's certificate is not checked there.".to_string());
        } else if draft.frontend.tls_client_auth_dicomweb == 0 {
            out.push(format!(
                "Client certificates are {} on the DICOMweb listener: the certificate is not checked. \
                 Tick \"Set client certificates to optional\" to change that.",
                client_auth(draft.frontend.tls_client_auth_dicomweb)
            ));
        }
    }
    if dimse && !dimse_frontend(draft) {
        out.push("The DIMSE frontend is not active on this instance.".to_string());
    }
    if dicomweb && !dicomweb_frontend(draft) {
        out.push("The DICOMweb frontend is not active on this instance.".to_string());
    }
    if !archive_backend(draft) {
        out.push(
            "The backend is a proxy: this gateway relays the token to the backend and does not \
             check it. The token means something only if the backend trusts this gateway's key."
                .to_string(),
        );
    }
    if archive_backend(draft) && draft.archive.accept_any_aet {
        out.push("The archive accepts any AE title, so no allowed-caller entry is needed.".to_string());
    }
    if !draft.auth.bind_identity {
        out.push(
            "Identity binding is off ([auth] bind_identity = false): the token is accepted from \
             any AE title and with any certificate."
                .to_string(),
        );
    }
    out
}

// ── Creating a client ─────────────────────────────────────────────────────────

/// Onboard a new client: issue its certificate and token, add its move
/// destination, allowed caller and CORS origin, and make the frontend trust
/// the gateway CA.
pub fn onboard(draft: &mut ConfigDraft, form: &OnboardForm, pki: &PkiContext) -> Result<Issued, String> {
    let ae_title = form.ae_title.trim().to_string();
    check_ae_title(&ae_title)?;
    if find_client(draft, &ae_title).is_some() {
        return Err(format!("A client {ae_title} exists already. Use its actions to issue new material."));
    }
    if same_ae(&ae_title, &draft.scp.ae_title) {
        return Err(format!("{ae_title} is this gateway's own AE title."));
    }
    if !draft.auth.enabled && !form.enable_auth {
        return Err(
            "Token authentication is off. Tick \"Switch on token authentication\" to create the \
             client — every other client then needs a token as well."
                .to_string(),
        );
    }
    let move_dest = match &form.move_destination {
        Some(dest) => Some(move_dest_edit(draft, &ae_title, &form.client_host, dest)?),
        None => None,
    };
    let caller = form.allowed_caller && archive_backend(draft) && !draft.archive.accept_any_aet;
    let caller_ip = if caller && form.caller_ip_from_host {
        let host = form.client_host.trim();
        if host.parse::<std::net::IpAddr>().is_err() {
            return Err(format!(
                "An allowed caller matches an IP address, and {host:?} is not one. \
                 Enter the client's address, or do not restrict the entry to it."
            ));
        }
        host.to_string()
    } else {
        String::new()
    };
    let origin = form.browser_origin.trim().trim_end_matches('/').to_string();
    if !origin.is_empty() {
        let url = reqwest::Url::parse(&origin).map_err(|e| format!("The browser origin {origin:?} is not a URL: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.path() != "/" {
            return Err(format!("The browser origin {origin:?} must be scheme://host[:port], nothing more."));
        }
    }

    let trust = FrontendTrust::plan(draft, pki)?;
    let cert = issue_cert(pki, &ae_title, form.validity_days, san_host(form), &form.key)?;
    let secret_key = signing_key(draft);
    let token = crate::auth::generate_token(&secret_key, &ae_title, Some(expiry(&cert)))
        .map_err(|e| format!("Could not issue the token: {e}"))?;

    // Nothing below fails: the draft changes all at once.
    draft.auth.enabled = true;
    draft.auth.secret_key = secret_key;
    draft.auth.clients.push(ClientAuthEdit {
        ae_title: ae_title.clone(),
        description: form.description.trim().to_string(),
        token_hash: crate::auth::hash_token(&token),
        created: now_rfc3339(),
        ..Default::default()
    });
    let row = draft.auth.clients.len() - 1;
    record_cert(&mut draft.auth.clients[row], &cert);
    if let Some(dest) = move_dest {
        draft.move_destinations.push(dest);
    }
    if caller {
        draft.archive.allowed_callers.push(AllowedCallerEdit { ip: caller_ip, aet: ae_title.clone() });
    }
    if !origin.is_empty() {
        let merged = merge_csv_values(&draft.frontend.cors_allowed_origins.replace('\n', ","), &origin);
        draft.frontend.cors_allowed_origins = parse_csv_items(&merged).join("\n");
    }
    if form.client_auth_optional {
        if form.dimse && draft.frontend.tls_dimse_enabled && draft.frontend.tls_client_auth_dimse == 0 {
            draft.frontend.tls_client_auth_dimse = 1;
        }
        if form.dicomweb && draft.frontend.tls_dicomweb_enabled && draft.frontend.tls_client_auth_dicomweb == 0 {
            draft.frontend.tls_client_auth_dicomweb = 1;
        }
    }
    let files = trust.apply(draft);

    let bundle = bundle(draft, pki, &ae_title, Some(&cert), Some(&token), form.dimse, form.dicomweb, &form.gateway_host)?;
    Ok(Issued { bundle, files })
}

/// The move destination for a new client, checked.
fn move_dest_edit(draft: &ConfigDraft, ae_title: &str, host: &str, dest: &MoveDestForm) -> Result<MoveDestEdit, String> {
    if draft.move_destinations.iter().any(|d| same_ae(&d.ae_title, ae_title)) {
        return Err(format!(
            "A move destination {ae_title} exists already. Adopt it from the unlinked entries instead."
        ));
    }
    let port = dest.port.trim();
    let send_rs_url = dest.send_rs_url.trim();
    if port.is_empty() && send_rs_url.is_empty() {
        return Err("A move destination needs a port, a STOW-RS URL, or both.".to_string());
    }
    if !port.is_empty() {
        port.parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("The move destination port {port:?} is not a port number."))?;
        if host.trim().is_empty() {
            return Err("A move destination with a port needs the client's host.".to_string());
        }
    }
    if !send_rs_url.is_empty() {
        reqwest::Url::parse(send_rs_url).map_err(|e| format!("The STOW-RS URL {send_rs_url:?} is not a URL: {e}"))?;
    }
    let max = dest.max_associations.trim();
    if !max.is_empty() && max.parse::<usize>().is_err() {
        return Err(format!("C-MOVE associations {max:?} is not a number."));
    }
    let tls_server_name = if dest.tls {
        let name = dest.tls_server_name.trim();
        if name.is_empty() { host.trim() } else { name }.to_string()
    } else {
        String::new()
    };
    Ok(MoveDestEdit {
        ae_title: ae_title.to_string(),
        host: if port.is_empty() { String::new() } else { host.trim().to_string() },
        port: port.to_string(),
        tls_server_name,
        tls_ca_cert: if dest.tls { dest.tls_ca_cert.trim().to_string() } else { String::new() },
        max_associations: max.to_string(),
        send_rs_url: send_rs_url.to_string(),
        ..Default::default()
    })
}

/// The move destination port a client's AE title implies (`RET<port>`).
pub fn implied_port(ae_title: &str) -> Option<u16> {
    aet_implied_port(ae_title)
}

fn san_host(form: &OnboardForm) -> Option<&str> {
    form.san_from_host.then_some(form.client_host.trim()).filter(|h| !h.is_empty())
}

fn issue_cert(
    pki: &PkiContext,
    ae_title: &str,
    validity_days: u32,
    san: Option<&str>,
    key: &KeySource,
) -> Result<IssuedCert, String> {
    let mut req = ClientCertRequest {
        ae_title: ae_title.to_string(),
        validity_days,
        ..Default::default()
    };
    if let Some(host) = san {
        req.add_san(host);
    }
    match key {
        KeySource::Generate(key_type) => pki.ca.issue_client(&req, *key_type),
        KeySource::Csr(pem) => pki.ca.sign_csr(pem, &req),
    }
}

/// The `[auth]` signing key, minted when there is none yet.
fn signing_key(draft: &ConfigDraft) -> String {
    match draft.auth.secret_key.trim() {
        "" => crate::auth::generate_secret_key(),
        key => key.to_string(),
    }
}

/// A token expires with the certificate issued alongside it.
fn expiry(cert: &IssuedCert) -> u64 {
    u64::try_from(cert.not_after.unix_timestamp()).unwrap_or(0)
}

/// A token without a certificate lives as long as a certificate would.
fn default_expiry() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    now + u64::from(pki::DEFAULT_CLIENT_VALIDITY_DAYS) * 86_400
}

fn record_cert(client: &mut ClientAuthEdit, cert: &IssuedCert) {
    client.cert_serial = cert.serial.clone();
    client.cert_fingerprint = cert.fingerprint.clone();
    client.cert_not_after = rfc3339(cert.not_after.unix_timestamp());
}

fn now_rfc3339() -> String {
    rfc3339(chrono::Utc::now().timestamp())
}

fn rfc3339(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

// ── Frontend trust ────────────────────────────────────────────────────────────

/// How the frontend comes to trust the gateway CA and check its CRL
/// (Decision 5), worked out before the draft is touched.
struct FrontendTrust {
    /// New `[frontend] tls_client_ca`, when it changes.
    client_ca: Option<String>,
    /// `[admin] tls_client_ca` to pin to the operator's CA, when the frontend
    /// moves off it.
    admin_client_ca: Option<String>,
    /// New `[frontend] tls_crl`, when it is unset.
    crl: Option<String>,
    files: Vec<FileWrite>,
}

impl FrontendTrust {
    fn plan(draft: &ConfigDraft, pki: &PkiContext) -> Result<Self, String> {
        let mut plan = Self { client_ca: None, admin_client_ca: None, crl: None, files: Vec::new() };
        let current = draft.frontend.tls_client_ca.trim();
        if current.is_empty() {
            plan.client_ca = Some(relative(pki.config_path, &pki.paths.ca_cert));
        } else {
            let current_path = anchored(pki.config_path, current);
            if !pki.paths.holds_gateway_ca(&current_path) {
                let operator = std::fs::read_to_string(&current_path).map_err(|e| {
                    format!("Cannot read the configured client CA {}: {e}", current_path.display())
                })?;
                let mut bundle = operator.trim_end().to_string();
                bundle.push('\n');
                bundle.push_str(pki.ca.cert_pem());
                plan.files.push(FileWrite { path: pki.paths.client_ca_bundle.clone(), contents: bundle, private: false });
                plan.client_ca = Some(relative(pki.config_path, &pki.paths.client_ca_bundle));
                if draft.admin.tls_client_ca.trim().is_empty() {
                    plan.admin_client_ca = Some(current.to_string());
                }
            }
        }
        if draft.frontend.tls_crl.trim().is_empty() {
            plan.crl = Some(relative(pki.config_path, &pki.paths.crl));
            if !pki.paths.crl.exists() {
                plan.files.push(FileWrite { path: pki.paths.crl.clone(), contents: pki.ca.crl(None, &[])?, private: false });
            }
        }
        Ok(plan)
    }

    fn apply(self, draft: &mut ConfigDraft) -> Vec<FileWrite> {
        if let Some(ca) = self.client_ca {
            draft.frontend.tls_client_ca = ca;
        }
        if let Some(ca) = self.admin_client_ca {
            draft.admin.tls_client_ca = ca;
        }
        if let Some(crl) = self.crl {
            draft.frontend.tls_crl = crl;
        }
        self.files
    }
}

/// `path` as the configuration should record it: relative to the
/// configuration's folder when it lies inside it. A relative path is joined
/// with `/` on every platform, so a configuration reads the same everywhere.
pub fn relative(config_path: &Path, path: &Path) -> String {
    let base = crate::config::base_dir(config_path);
    match path.strip_prefix(&base) {
        Ok(rel) => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

/// A path from the configuration, anchored at its folder as the gateway reads it.
pub fn anchored(config_path: &Path, path: &str) -> PathBuf {
    let p = Path::new(path.trim());
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        crate::config::base_dir(config_path).join(p)
    }
}

/// The CRL with `serials` added, as a file to write.
fn revoke(draft: &ConfigDraft, pki: &PkiContext, serials: &[&str]) -> Result<Option<FileWrite>, String> {
    let serials: Vec<&str> = serials.iter().copied().filter(|s| !s.trim().is_empty()).collect();
    if serials.is_empty() {
        return Ok(None);
    }
    let path = match draft.frontend.tls_crl.trim() {
        "" => pki.paths.crl.clone(),
        configured => anchored(pki.config_path, configured),
    };
    let existing = std::fs::read_to_string(&path).ok();
    let crl = pki.ca.crl(existing.as_deref(), &serials)?;
    Ok(Some(FileWrite { path, contents: crl, private: false }))
}

// ── Actions on an existing client ─────────────────────────────────────────────

/// A per-client action: what to issue anew, and how.
#[derive(Debug, Clone)]
pub struct ReissueRequest {
    pub ae_title: String,
    pub what: Reissue,
    /// Days; 0 means [`pki::DEFAULT_CLIENT_VALIDITY_DAYS`].
    pub validity_days: u32,
    /// A subject alternative name for a new certificate.
    pub san: Option<String>,
    /// What `connection.txt` describes.
    pub dimse: bool,
    pub dicomweb: bool,
    pub gateway_host: String,
}

/// Issue a client new material: a token, a certificate, or both. A replaced
/// certificate is revoked.
pub fn reissue(draft: &mut ConfigDraft, req: &ReissueRequest, pki: &PkiContext) -> Result<Issued, String> {
    let ReissueRequest { ae_title, what, validity_days, san, dimse, dicomweb, gateway_host } = req;
    let (validity_days, san, dimse, dicomweb) = (*validity_days, san.as_deref(), *dimse, *dicomweb);
    let row = find_client(draft, ae_title).ok_or_else(|| format!("No client {ae_title}."))?;
    let ae_title = draft.auth.clients[row].ae_title.trim().to_string();
    check_ae_title(&ae_title)?;

    let (want_token, key) = match what {
        Reissue::Token => (true, None),
        Reissue::Certificate(key) => (false, Some(key)),
        Reissue::Both(key) => (true, Some(key)),
    };
    let mut files = Vec::new();
    let mut trust = None;
    let cert = match key {
        Some(key) => {
            trust = Some(FrontendTrust::plan(draft, pki)?);
            let old = draft.auth.clients[row].cert_serial.clone();
            files.extend(revoke(draft, pki, &[&old])?);
            Some(issue_cert(pki, &ae_title, validity_days, san, key)?)
        }
        None => None,
    };
    let secret_key = signing_key(draft);
    let token = if want_token {
        // Expires with the certificate — the new one, else the current one.
        let exp = match &cert {
            Some(cert) => expiry(cert),
            None => cert_expiry(&draft.auth.clients[row]).unwrap_or_else(default_expiry),
        };
        Some(
            crate::auth::generate_token(&secret_key, &ae_title, Some(exp))
                .map_err(|e| format!("Could not issue the token: {e}"))?,
        )
    } else {
        None
    };

    draft.auth.enabled = true;
    draft.auth.secret_key = secret_key;
    let client = &mut draft.auth.clients[row];
    if let Some(token) = &token {
        client.token_hash = crate::auth::hash_token(token);
    }
    if let Some(cert) = &cert {
        record_cert(client, cert);
    }
    if let Some(trust) = trust {
        files.extend(trust.apply(draft));
    }

    let bundle = bundle(draft, pki, &ae_title, cert.as_ref(), token.as_deref(), dimse, dicomweb, gateway_host)?;
    Ok(Issued { bundle, files })
}

fn cert_expiry(client: &ClientAuthEdit) -> Option<u64> {
    chrono::DateTime::parse_from_rfc3339(client.cert_not_after.trim())
        .ok()
        .and_then(|t| u64::try_from(t.timestamp()).ok())
}

/// Revoke a client's certificate and forget it; the token stays.
pub fn revoke_certificate(draft: &mut ConfigDraft, ae_title: &str, pki: &PkiContext) -> Result<Vec<FileWrite>, String> {
    let row = find_client(draft, ae_title).ok_or_else(|| format!("No client {ae_title}."))?;
    let serial = draft.auth.clients[row].cert_serial.clone();
    if serial.trim().is_empty() {
        return Err(format!("{ae_title} has no certificate from the gateway CA."));
    }
    let files: Vec<FileWrite> = revoke(draft, pki, &[&serial])?.into_iter().collect();
    let client = &mut draft.auth.clients[row];
    client.cert_serial.clear();
    client.cert_fingerprint.clear();
    client.cert_not_after.clear();
    Ok(files)
}

/// Remove a client: revoke its certificate, and delete its token, its move
/// destination and its allowed-caller entries.
///
/// `pki` is `None` when there is no gateway CA; a client with a certificate
/// cannot then be removed, because its certificate could not be revoked.
pub fn remove(draft: &mut ConfigDraft, ae_title: &str, pki: Option<&PkiContext>) -> Result<Vec<FileWrite>, String> {
    let row = find_client(draft, ae_title).ok_or_else(|| format!("No client {ae_title}."))?;
    let serial = draft.auth.clients[row].cert_serial.clone();
    let files = match (serial.trim().is_empty(), pki) {
        (true, _) => Vec::new(),
        (false, Some(pki)) => revoke(draft, pki, &[&serial])?.into_iter().collect(),
        (false, None) => {
            return Err(format!(
                "{ae_title} has a certificate, and the gateway CA to revoke it with cannot be read."
            ))
        }
    };
    draft.auth.clients.remove(row);
    draft.move_destinations.retain(|d| !same_ae(&d.ae_title, ae_title));
    draft.archive.allowed_callers.retain(|c| !same_ae(&c.aet, ae_title));
    Ok(files)
}

/// Create the client record for a move destination or allowed caller that no
/// client owns. It has no token and no certificate until one is issued.
pub fn adopt(draft: &mut ConfigDraft, ae_title: &str) -> Result<(), String> {
    let ae_title = ae_title.trim();
    check_ae_title(ae_title)?;
    if find_client(draft, ae_title).is_some() {
        return Err(format!("A client {ae_title} exists already."));
    }
    let known = draft.move_destinations.iter().any(|d| same_ae(&d.ae_title, ae_title))
        || draft.archive.allowed_callers.iter().any(|c| same_ae(&c.aet, ae_title));
    if !known {
        return Err(format!("Nothing refers to {ae_title}."));
    }
    draft.auth.enabled = true;
    if draft.auth.secret_key.trim().is_empty() {
        draft.auth.secret_key = crate::auth::generate_secret_key();
    }
    draft.auth.clients.push(ClientAuthEdit {
        ae_title: ae_title.to_string(),
        description: "adopted".to_string(),
        created: now_rfc3339(),
        ..Default::default()
    });
    Ok(())
}

/// AE titles of move destinations and allowed callers that no client owns.
pub fn unlinked(draft: &ConfigDraft) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let names = draft
        .move_destinations
        .iter()
        .map(|d| d.ae_title.trim())
        .chain(draft.archive.allowed_callers.iter().map(|c| c.aet.trim()));
    for name in names {
        if !name.is_empty() && find_client(draft, name).is_none() && !out.iter().any(|o| o == name) {
            out.push(name.to_string());
        }
    }
    out
}

/// Issue the frontend's server certificate from the gateway CA and point
/// `[frontend] tls_cert`/`tls_key` at it (Decision 12a). Clients that trust
/// `ca.pem` then need nothing new when it is renewed.
pub fn issue_server_cert(
    draft: &mut ConfigDraft,
    details: &pki::CertDetails,
    pki: &PkiContext,
) -> Result<Vec<FileWrite>, String> {
    let (chain, key) = pki.ca.issue_server(details)?;
    let cert_path = pki.paths.dir.join("server.pem");
    let key_path = pki.paths.dir.join("server.key");
    draft.frontend.tls_cert = relative(pki.config_path, &cert_path);
    draft.frontend.tls_key = relative(pki.config_path, &key_path);
    Ok(vec![
        FileWrite { path: cert_path, contents: chain, private: false },
        FileWrite { path: key_path, contents: key, private: true },
    ])
}

/// Write `files`, keeping what each held before so [`Written::undo`] can put
/// it back when the configuration that needs them is not saved after all.
pub fn write_files(files: &[FileWrite]) -> Result<Written, String> {
    let mut written = Written(Vec::new());
    for file in files {
        let previous = std::fs::read(&file.path).ok();
        let result = file
            .path
            .parent()
            .map_or(Ok(()), |dir| std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display())))
            .and_then(|()| {
                if file.private {
                    pki::write_private(&file.path, &file.contents)
                } else {
                    std::fs::write(&file.path, &file.contents).map_err(|e| format!("cannot write {}: {e}", file.path.display()))
                }
            });
        written.0.push((file.path.clone(), previous));
        if let Err(e) = result {
            written.undo();
            return Err(e);
        }
    }
    Ok(written)
}

/// Files [`write_files`] wrote, with what they held before.
pub struct Written(Vec<(PathBuf, Option<Vec<u8>>)>);

impl Written {
    /// Put every file back as it was, newest first.
    pub fn undo(self) {
        for (path, previous) in self.0.into_iter().rev() {
            let _ = match previous {
                Some(bytes) => std::fs::write(&path, bytes),
                None => std::fs::remove_file(&path),
            };
        }
    }
}

// ── The bundle ────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn bundle(
    draft: &ConfigDraft,
    pki: &PkiContext,
    ae_title: &str,
    cert: Option<&IssuedCert>,
    token: Option<&str>,
    dimse: bool,
    dicomweb: bool,
    gateway_host: &str,
) -> Result<Bundle, String> {
    let server_chain = draft_server_chain(draft, pki.config_path);
    let p12_password = cert.and_then(|c| c.key_pem.as_ref()).map(|_| pki::random_password());

    let mut entries: Vec<(&str, Vec<u8>)> = Vec::new();
    if let Some(cert) = cert {
        entries.push(("client.crt.pem", cert.cert_pem.clone().into_bytes()));
        if let (Some(key), Some(password)) = (&cert.key_pem, &p12_password) {
            entries.push(("client.key.pem", key.clone().into_bytes()));
            entries.push(("client.p12", pki::pkcs12(&cert.cert_pem, key, pki.ca.cert_pem(), password)?));
        }
    }
    entries.push(("ca.pem", pki.ca.cert_pem().as_bytes().to_vec()));
    if let Some(chain) = &server_chain {
        entries.push(("server.crt.pem", chain.clone().into_bytes()));
    }
    if let Some(token) = token {
        entries.push(("token.jwt", format!("{token}\n").into_bytes()));
    }
    let info = ConnectionInfo::of(draft, pki, ae_title, gateway_host);
    entries.push((
        "connection.txt",
        info.render(cert, token.is_some(), server_chain.is_some(), p12_password.is_some(), dimse, dicomweb)
            .into_bytes(),
    ));

    let folder = file_safe(ae_title);
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o600);
    // ZIP stores local time without a zone; left unset, every entry is dated 1980.
    let now = chrono::Local::now().naive_local();
    {
        use chrono::{Datelike, Timelike};
        if let Ok(stamp) = zip::DateTime::from_date_and_time(
            u16::try_from(now.year()).unwrap_or(1980),
            now.month() as u8,
            now.day() as u8,
            now.hour() as u8,
            now.minute() as u8,
            now.second() as u8,
        ) {
            options = options.last_modified_time(stamp);
        }
    }
    for (name, bytes) in &entries {
        zip.start_file(format!("{folder}/{name}"), options)
            .and_then(|()| zip.write_all(bytes).map_err(Into::into))
            .map_err(|e| format!("Cannot build the bundle: {e}"))?;
    }
    let zip = zip.finish().map_err(|e| format!("Cannot build the bundle: {e}"))?.into_inner();

    Ok(Bundle {
        ae_title: ae_title.to_string(),
        zip,
        file_name: format!("{folder}-bundle.zip"),
        p12_password,
        serial: cert.map(|c| c.serial.clone()),
        token_issued: token.is_some(),
    })
}

/// An AE title as a file name: anything but letters, digits, `-` and `_`
/// becomes `_`.
fn file_safe(ae_title: &str) -> String {
    ae_title
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

/// The configured frontend certificate chain, when there is one to read.
fn draft_server_chain(draft: &ConfigDraft, config_path: &Path) -> Option<String> {
    let cert = draft.frontend.tls_cert.trim();
    if cert.is_empty() {
        return None;
    }
    std::fs::read_to_string(anchored(config_path, cert)).ok()
}

/// A default for "how clients reach the gateway": the `public_url` host, else
/// a named SCP host, else this machine's name.
pub fn default_gateway_host(draft: &ConfigDraft) -> String {
    if let Ok(url) = reqwest::Url::parse(draft.frontend.public_url.trim())
        && let Some(host) = url.host_str()
    {
        return host.to_string();
    }
    let scp = draft.scp.host.trim();
    if !scp.is_empty() && scp != "0.0.0.0" && scp != "::" && scp != "[::]" {
        return scp.to_string();
    }
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(name) = std::env::var(var)
            && !name.trim().is_empty()
        {
            return name.trim().to_string();
        }
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// What `connection.txt` says, gathered from the draft.
struct ConnectionInfo {
    gateway_name: String,
    gateway_aet: String,
    host: String,
    dimse_active: bool,
    dimse_port: String,
    dimse_tls: bool,
    dimse_client_auth: &'static str,
    dicomweb_active: bool,
    dicomweb_url: String,
    dicomweb_tls: bool,
    dicomweb_client_auth: &'static str,
    client_aet: String,
    move_destination: Option<String>,
    bind_identity: bool,
    proxy: bool,
    server_cert_from_ca: bool,
}

impl ConnectionInfo {
    fn of(draft: &ConfigDraft, pki: &PkiContext, ae_title: &str, gateway_host: &str) -> Self {
        let host = match gateway_host.trim() {
            "" => default_gateway_host(draft),
            h => h.to_string(),
        };
        let dicomweb_tls = draft.frontend.tls_dicomweb_enabled;
        let dicomweb_url = match draft.frontend.public_url.trim() {
            "" => {
                let port = draft.frontend.bind_addr.trim().rsplit(':').next().unwrap_or("8080");
                let path = match draft.frontend.path.trim() {
                    "" => "/dicomweb",
                    p => p,
                };
                format!("{}://{host}:{port}{path}", if dicomweb_tls { "https" } else { "http" })
            }
            url => url.trim_end_matches('/').to_string(),
        };
        let move_destination = draft
            .move_destinations
            .iter()
            .find(|d| same_ae(&d.ae_title, ae_title))
            .map(|d| {
                let mut ways = Vec::new();
                if !d.port.trim().is_empty() {
                    let tls = if d.tls_server_name.trim().is_empty() { "" } else { " (TLS)" };
                    ways.push(format!("C-STORE to {}:{}{tls}", d.host.trim(), d.port.trim()));
                }
                if !d.send_rs_url.trim().is_empty() {
                    ways.push(format!("STOW-RS to {}", d.send_rs_url.trim()));
                }
                ways.join(", or ")
            });
        let modes = super::draft::FRONTEND_CLIENT_AUTH_MODES;
        Self {
            gateway_name: pki.gateway_name.to_string(),
            gateway_aet: draft.scp.ae_title.trim().to_string(),
            host,
            dimse_active: dimse_frontend(draft),
            dimse_port: draft.scp.port.trim().to_string(),
            dimse_tls: draft.frontend.tls_dimse_enabled,
            dimse_client_auth: modes[draft.frontend.tls_client_auth_dimse.min(2)],
            dicomweb_active: dicomweb_frontend(draft),
            dicomweb_url,
            dicomweb_tls,
            dicomweb_client_auth: modes[draft.frontend.tls_client_auth_dicomweb.min(2)],
            client_aet: ae_title.to_string(),
            move_destination,
            bind_identity: draft.auth.bind_identity,
            proxy: !archive_backend(draft),
            server_cert_from_ca: server_cert_issued_by(draft, pki),
        }
    }

    fn render(
        &self,
        cert: Option<&IssuedCert>,
        token: bool,
        server_cert: bool,
        p12: bool,
        dimse: bool,
        dicomweb: bool,
    ) -> String {
        let tls = |on: bool, client_auth: &str| match (on, client_auth) {
            (false, _) => "off".to_string(),
            (true, "off") => "on, no client certificate requested".to_string(),
            (true, mode) => format!("on, client certificate {mode}"),
        };
        let mut t = String::new();
        let mut line = |s: &str| {
            t.push_str(s);
            t.push('\n');
        };
        line(&format!("Connection details for {} — DICOM Gateway \"{}\"", self.client_aet, self.gateway_name));
        line(&format!("Issued {}", now_rfc3339()));
        line("");
        line(&format!("Your AE title:        {}", self.client_aet));
        if let Some(cert) = cert {
            line(&format!(
                "Your certificate:     CN={}, {} key, serial {}, valid until {}",
                self.client_aet,
                cert.key_label,
                cert.serial,
                rfc3339(cert.not_after.unix_timestamp())
            ));
        }
        line("");
        if dimse {
            line("DIMSE");
            if !self.dimse_active {
                line("  (the DIMSE frontend is not active on this gateway)");
            }
            line(&format!("  Called AE title:    {}", self.gateway_aet));
            line(&format!("  Host:               {}", self.host));
            line(&format!("  Port:               {}", self.dimse_port));
            line(&format!("  TLS:                {}", tls(self.dimse_tls, self.dimse_client_auth)));
            line(&format!(
                "  Calling AE title:   {}{}",
                self.client_aet,
                if self.bind_identity { " — must be exactly this; the token is bound to it" } else { "" }
            ));
            if token {
                line("  Token:              send the contents of token.jwt as User Identity Negotiation,");
                line("                      identity type 5 (JWT), in the A-ASSOCIATE-RQ.");
            }
            match &self.move_destination {
                Some(dest) => line(&format!("  C-MOVE destination: {} — the gateway sends by {dest}", self.client_aet)),
                None => line("  C-MOVE destination: none configured for you; use C-GET"),
            }
            line("");
        }
        if dicomweb {
            line("DICOMweb");
            if !self.dicomweb_active {
                line("  (the DICOMweb frontend is not active on this gateway)");
            }
            line(&format!("  Base URL:           {}", self.dicomweb_url));
            line(&format!("  TLS:                {}", tls(self.dicomweb_tls, self.dicomweb_client_auth)));
            if token {
                line("  Token:              header \"Authorization: Bearer <contents of token.jwt>\"");
            }
            if cert.is_some() && self.dicomweb_tls {
                line("  Example:");
                line(&format!(
                    "    curl --cert client.crt.pem --key client.key.pem --cacert {} \\",
                    if self.server_cert_from_ca || !server_cert { "ca.pem" } else { "server.crt.pem" }
                ));
                if token {
                    line("         -H \"Authorization: Bearer $(cat token.jwt)\" \\");
                }
                line(&format!("         \"{}/studies?limit=1\"", self.dicomweb_url));
            }
            line("");
        }
        if self.proxy && token {
            line("Note: this gateway relays the token to its backend and does not check it itself.");
            line("");
        }
        line("Files");
        if cert.is_some() {
            line("  client.crt.pem      your certificate");
            if p12 {
                line("  client.key.pem      its private key — keep it secret; the gateway kept no copy");
                line("  client.p12          both as PKCS#12; the password was shown once on the gateway's page");
            } else {
                line("                      signed from your certificate signing request; your key never left you");
            }
        }
        line("  ca.pem              the gateway CA, which issued your certificate");
        if server_cert {
            line(&format!(
                "  server.crt.pem      the gateway's server certificate{}",
                if self.server_cert_from_ca {
                    " (issued by ca.pem: trusting ca.pem is enough; pin this if your toolkit wants the certificate itself)"
                } else {
                    " — trust or pin it to verify the gateway"
                }
            ));
        }
        if token {
            line("  token.jwt           your bearer token — keep it secret; it expires with your certificate");
        }
        t
    }
}

/// Whether the configured server certificate was issued by the gateway CA.
fn server_cert_issued_by(draft: &ConfigDraft, pki: &PkiContext) -> bool {
    server_cert_summary(draft, pki.config_path, Some(pki.ca)).is_some_and(|(_, from_ca)| from_ca)
}

/// The configured frontend certificate's subject, and whether `ca` issued it;
/// `None` when no certificate is configured or it cannot be read.
pub fn server_cert_summary(draft: &ConfigDraft, config_path: &Path, ca: Option<&GatewayCa>) -> Option<(String, bool)> {
    let chain = draft_server_chain(draft, config_path)?;
    let leaf = rustls_pemfile::certs(&mut chain.as_bytes()).next()?.ok()?;
    let (_, leaf) = x509_parser::parse_x509_certificate(&leaf).ok()?;
    let from_ca = ca
        .and_then(|ca| x509_parser::parse_x509_certificate(ca.cert_der()).ok())
        .is_some_and(|(_, ca)| leaf.issuer() == ca.subject() && leaf.verify_signature(Some(ca.public_key())).is_ok());
    Some((leaf.subject().to_string(), from_ca))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;

    const SAMPLE: &str = r#"
[frontend]
mode = "both"
tls_cert = "server.pem"
tls_key = "server.key"
tls_dimse_enabled = true
tls_dicomweb_enabled = true

[frontend.scp]
ae_title = "GATEWAY"
host = "0.0.0.0"
port = 11112

[frontend.dicomweb]
bind_addr = "0.0.0.0:8080"
path = "/dicomweb"
public_url = "https://gw.example.org:8080/dicomweb"

[backend]
mode = "archive"

[archive]
dir = "archive"
accept_any_aet = false
"#;

    struct Fixture {
        dir: tempfile::TempDir,
        config: PathBuf,
        paths: PkiPaths,
        ca: GatewayCa,
    }

    impl Fixture {
        fn new(text: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("gw.toml");
            std::fs::write(&config, text).unwrap();
            let (cert, key) = pki::self_signed(&Default::default()).unwrap();
            std::fs::write(dir.path().join("server.pem"), cert).unwrap();
            std::fs::write(dir.path().join("server.key"), key).unwrap();
            let paths = PkiPaths::of(&config, &Default::default());
            let (ca, _) = GatewayCa::ensure(&paths, "gw").unwrap();
            Self { dir, config, paths, ca }
        }

        fn ctx(&self) -> PkiContext<'_> {
            PkiContext { config_path: &self.config, paths: &self.paths, ca: &self.ca, gateway_name: "gw" }
        }

        fn draft(&self) -> ConfigDraft {
            ConfigDraft::read(&self.config).unwrap()
        }

        /// Write the files and the draft, as the page does, and check the
        /// gateway would start with the result.
        fn save(&self, draft: &mut ConfigDraft, files: &[FileWrite]) {
            write_files(files).unwrap();
            draft.write_checked(&self.config).expect("the result starts");
        }
    }

    fn form(ae: &str) -> OnboardForm {
        OnboardForm {
            ae_title: ae.into(),
            description: "CT scanner".into(),
            dimse: true,
            dicomweb: true,
            client_host: "10.0.0.9".into(),
            san_from_host: true,
            move_destination: Some(MoveDestForm { port: "104".into(), ..Default::default() }),
            allowed_caller: true,
            caller_ip_from_host: true,
            enable_auth: true,
            client_auth_optional: true,
            ..Default::default()
        }
    }

    fn unzip(zip: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        let mut out = std::collections::BTreeMap::new();
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            out.insert(file.name().unwrap().to_string(), bytes);
        }
        out
    }

    #[test]
    fn onboarding_creates_every_part_and_a_startable_configuration() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        let issued = onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();

        assert!(draft.auth.enabled);
        let client = draft.auth.clients[0].clone();
        assert_eq!(client.ae_title, "CT1");
        assert_eq!(Some(client.cert_serial.clone()), issued.bundle.serial);
        assert!(!client.token_hash.is_empty() && !client.created.is_empty());
        assert_eq!(draft.move_destinations[0].host, "10.0.0.9");
        assert_eq!(draft.move_destinations[0].port, "104");
        assert_eq!(draft.archive.allowed_callers[0].aet, "CT1");
        assert_eq!(draft.archive.allowed_callers[0].ip, "10.0.0.9");
        assert_eq!(draft.frontend.tls_client_ca, "pki/gw/ca.pem");
        assert_eq!(draft.frontend.tls_crl, "pki/gw/crl.pem");
        assert_eq!(draft.frontend.tls_client_auth_dimse, 1, "raised to optional");
        assert_eq!(draft.frontend.tls_client_auth_dicomweb, 1);

        let files = unzip(&issued.bundle.zip);
        let names: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "CT1/ca.pem",
                "CT1/client.crt.pem",
                "CT1/client.key.pem",
                "CT1/client.p12",
                "CT1/connection.txt",
                "CT1/server.crt.pem",
                "CT1/token.jwt"
            ]
        );
        let token = String::from_utf8(files["CT1/token.jwt"].clone()).unwrap();
        assert_eq!(crate::auth::hash_token(token.trim()), client.token_hash);
        let info = String::from_utf8(files["CT1/connection.txt"].clone()).unwrap();
        assert!(info.contains("Called AE title:    GATEWAY"), "{info}");
        assert!(info.contains("gw.example.org"), "{info}");
        assert!(info.contains("https://gw.example.org:8080/dicomweb"), "{info}");
        assert!(info.contains("C-STORE to 10.0.0.9:104"), "{info}");
        assert!(issued.bundle.p12_password.is_some());

        fx.save(&mut draft, &issued.files);
        let cfg = crate::config::load(&fx.config).unwrap();
        let auth = cfg.auth.unwrap();
        // The token validates against what was saved, and expires with the certificate.
        assert_eq!(crate::auth::validate_token(&auth, token.trim()).unwrap(), "CT1");
        assert_eq!(auth.clients[0].cert_not_after, Some(client.cert_not_after.clone()));
        assert!(fx.paths.crl.exists());
    }

    #[test]
    fn a_duplicate_or_malformed_ae_title_is_refused_and_the_draft_untouched() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();
        let before = draft.auth.clients.clone();

        for ae in ["CT1", "", "WAY_TOO_LONG_AE_TITLE", "BACK\\SLASH", "GATEWAY"] {
            assert!(onboard(&mut draft, &form(ae), &fx.ctx()).is_err(), "{ae:?}");
        }
        let mut bad_port = form("CT2");
        bad_port.move_destination = Some(MoveDestForm { port: "99999".into(), ..Default::default() });
        assert!(onboard(&mut draft, &bad_port, &fx.ctx()).is_err());
        assert_eq!(draft.auth.clients, before);
        assert_eq!(draft.move_destinations.len(), 1);
    }

    #[test]
    fn switching_authentication_on_needs_consent() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        let mut f = form("CT1");
        f.enable_auth = false;
        let err = onboard(&mut draft, &f, &fx.ctx()).unwrap_err();
        assert!(err.contains("Switch on token authentication"), "{err}");
        assert!(!draft.auth.enabled);
    }

    /// An operator CA stays trusted: the frontend moves to a bundle of both,
    /// and the admin UI stays on the operator CA alone.
    #[test]
    fn an_operator_ca_is_bundled_and_kept_for_the_admin_ui() {
        let text = SAMPLE.replace(
            "tls_dicomweb_enabled = true",
            "tls_dicomweb_enabled = true\ntls_client_ca = \"operator-ca.pem\"\ntls_client_auth_dimse = \"required\"",
        );
        let fx = Fixture::new(&text);
        let operator = GatewayCa::create("operator").unwrap();
        std::fs::write(fx.dir.path().join("operator-ca.pem"), operator.cert_pem()).unwrap();

        let mut draft = fx.draft();
        let issued = onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();
        assert_eq!(draft.frontend.tls_client_ca, "pki/gw/client-ca-bundle.pem");
        assert!(draft.admin.tls_client_ca.ends_with("operator-ca.pem"), "{}", draft.admin.tls_client_ca);
        let bundle = issued.files.iter().find(|f| f.path == fx.paths.client_ca_bundle).unwrap();
        assert!(bundle.contents.contains(operator.cert_pem().trim()));
        assert!(bundle.contents.contains(fx.ca.cert_pem().trim()));
        fx.save(&mut draft, &issued.files);
        crate::config::load(&fx.config).unwrap();
    }

    #[test]
    fn removing_a_client_revokes_its_certificate_and_deletes_every_part() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        let issued = onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();
        fx.save(&mut draft, &issued.files);
        let serial = issued.bundle.serial.unwrap();

        let mut draft = fx.draft();
        let files = remove(&mut draft, "CT1", Some(&fx.ctx())).unwrap();
        assert!(draft.auth.clients.is_empty());
        assert!(draft.move_destinations.is_empty());
        assert!(draft.archive.allowed_callers.is_empty());
        fx.save(&mut draft, &files);
        let crl = std::fs::read_to_string(&fx.paths.crl).unwrap();
        let revoked = pki::revoked_serials(&crl).unwrap();
        assert_eq!(revoked.len(), 1);
        assert_eq!(hex::encode(&revoked[0].0), serial);
    }

    #[test]
    fn a_new_certificate_revokes_the_old_one_and_a_new_token_replaces_the_hash() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        let first = onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();
        fx.save(&mut draft, &first.files);
        let old_serial = first.bundle.serial.unwrap();
        let old_hash = draft.auth.clients[0].token_hash.clone();

        let mut draft = fx.draft();
        let req = |what| ReissueRequest {
            ae_title: "CT1".into(),
            what,
            validity_days: 30,
            san: None,
            dimse: true,
            dicomweb: false,
            gateway_host: String::new(),
        };
        let again = reissue(&mut draft, &req(Reissue::Certificate(KeySource::Generate(KeyType::Rsa2048))), &fx.ctx())
            .unwrap();
        assert!(!again.bundle.token_issued);
        assert_ne!(draft.auth.clients[0].cert_serial, old_serial);
        assert_eq!(draft.auth.clients[0].token_hash, old_hash, "the token stays");
        let names: Vec<String> = unzip(&again.bundle.zip).into_keys().collect();
        assert!(!names.iter().any(|n| n.ends_with("token.jwt")), "{names:?}");
        fx.save(&mut draft, &again.files);
        let revoked = pki::revoked_serials(&std::fs::read_to_string(&fx.paths.crl).unwrap()).unwrap();
        assert_eq!(hex::encode(&revoked[0].0), old_serial);

        let mut draft = fx.draft();
        let token = reissue(&mut draft, &req(Reissue::Token), &fx.ctx()).unwrap();
        assert!(token.bundle.token_issued && token.bundle.serial.is_none());
        assert_ne!(draft.auth.clients[0].token_hash, old_hash);
    }

    #[test]
    fn a_csr_client_gets_no_key_and_no_pkcs12() {
        let fx = Fixture::new(SAMPLE);
        let key = rcgen::KeyPair::generate().unwrap();
        let mut asked = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        asked.distinguished_name.push(rcgen::DnType::CommonName, "whatever");
        let csr = asked.serialize_request(&key).unwrap().pem().unwrap();

        let mut draft = fx.draft();
        let mut f = form("CT2");
        f.key = KeySource::Csr(csr);
        let issued = onboard(&mut draft, &f, &fx.ctx()).unwrap();
        assert!(issued.bundle.p12_password.is_none());
        let files = unzip(&issued.bundle.zip);
        assert!(files.contains_key("CT2/client.crt.pem"));
        assert!(!files.contains_key("CT2/client.key.pem"));
        assert!(!files.contains_key("CT2/client.p12"));
        let der = rustls_pemfile::certs(&mut files["CT2/client.crt.pem"].as_slice()).next().unwrap().unwrap();
        assert_eq!(pki::common_name(&der).as_deref(), Some("CT2"));
    }

    #[test]
    fn unlinked_entries_can_be_adopted() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        draft.move_destinations.push(MoveDestEdit { ae_title: "OLDWS".into(), ..Default::default() });
        draft.archive.allowed_callers.push(AllowedCallerEdit { aet: "OLDWS".into(), ip: String::new() });
        draft.archive.allowed_callers.push(AllowedCallerEdit { aet: "PACS2".into(), ip: String::new() });
        assert_eq!(unlinked(&draft), ["OLDWS", "PACS2"]);

        adopt(&mut draft, "OLDWS").unwrap();
        assert_eq!(unlinked(&draft), ["PACS2"]);
        assert!(draft.auth.clients[0].token_hash.is_empty());
        assert!(adopt(&mut draft, "NOBODY").is_err());
        fx.save(&mut draft, &[]);
    }

    #[test]
    fn a_proxy_backend_and_open_archive_are_warned_about() {
        let fx = Fixture::new(&SAMPLE.replace("accept_any_aet = false", "accept_any_aet = true"));
        let draft = fx.draft();
        let w = warnings(&draft, true, true);
        assert!(w.iter().any(|w| w.contains("Token authentication is off")), "{w:?}");
        assert!(w.iter().any(|w| w.contains("accepts any AE title")), "{w:?}");
        assert!(w.iter().any(|w| w.contains("not checked")), "{w:?}");

        let mut proxy = fx.draft();
        proxy.backend.mode = 1;
        assert!(warnings(&proxy, true, false).iter().any(|w| w.contains("proxy")));
    }

    #[test]
    fn written_files_can_be_undone() {
        let fx = Fixture::new(SAMPLE);
        let kept = fx.dir.path().join("kept.pem");
        std::fs::write(&kept, "before").unwrap();
        let fresh = fx.dir.path().join("new/fresh.pem");
        let written = write_files(&[
            FileWrite { path: kept.clone(), contents: "after".into(), private: false },
            FileWrite { path: fresh.clone(), contents: "key".into(), private: true },
        ])
        .unwrap();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "after");
        written.undo();
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "before");
        assert!(!fresh.exists());
    }

    #[test]
    fn the_server_certificate_can_be_issued_from_the_ca() {
        let fx = Fixture::new(SAMPLE);
        let mut draft = fx.draft();
        let files = issue_server_cert(
            &mut draft,
            &pki::CertDetails { san_dns_csv: "gw.example.org".into(), ..Default::default() },
            &fx.ctx(),
        )
        .unwrap();
        assert_eq!(draft.frontend.tls_cert, "pki/gw/server.pem");
        assert!(files[1].private);
        fx.save(&mut draft, &files);
        crate::config::load(&fx.config).unwrap();
    }

    #[test]
    fn a_server_certificate_from_the_ca_is_recognised() {
        let fx = Fixture::new(SAMPLE);
        let (chain, key) = fx.ca.issue_server(&Default::default()).unwrap();
        std::fs::write(fx.dir.path().join("server.pem"), chain).unwrap();
        std::fs::write(fx.dir.path().join("server.key"), key).unwrap();
        let mut draft = fx.draft();
        let issued = onboard(&mut draft, &form("CT1"), &fx.ctx()).unwrap();
        let info = String::from_utf8(unzip(&issued.bundle.zip)["CT1/connection.txt"].clone()).unwrap();
        assert!(info.contains("trusting ca.pem is enough"), "{info}");
    }
}
