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
//! A new instance from a handful of answers (plan 47).
//!
//! The tray's New-instance wizard asks for the few values that have no usable
//! default, checks them against the other configurations in the deployment
//! folder and against this machine, and writes a configuration that starts.
//! Everything beyond that is configured in the new instance's web UI, which
//! the written file always switches on.
//!
//! Nothing here draws or blocks: the wizard calls [`proposal`] once, [`check`]
//! on every change and [`create`] at the end. What the outside world looks
//! like — other configs, ports in use, an installed service of the same name —
//! comes in as a [`Neighbourhood`] and a [`ServiceCheck`], so tests can fake
//! both.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, Context as _, Result};

use crate::config::{self, BackendMode, Config, FrontendMode, Listener};

use super::onboard::check_ae_title;

/// Built-in defaults, which proposals start counting up from.
pub const DEFAULT_DIMSE_PORT: u16 = 11112;
pub const DEFAULT_DICOMWEB_PORT: u16 = 8080;
pub const DEFAULT_ADMIN_PORT: u16 = 8443;

/// Where the listeners bind. The SCP and DICOMweb serve the network; the
/// admin UI stays on this machine (plan 47, decision 3).
const NETWORK_HOST: &str = "0.0.0.0";
const ADMIN_HOST: &str = "127.0.0.1";

/// Shortest admin password accepted.
pub const MIN_PASSWORD_LEN: usize = 8;

// ── Form ──────────────────────────────────────────────────────────────────────

/// What the new instance is for. Decides which fields are asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    /// Stores what it receives: DIMSE and DICOMweb in, local archive behind.
    #[default]
    Archive,
    /// DIMSE in, relayed to a DICOMweb server.
    DimseToDicomWeb,
    /// DICOMweb in, relayed to a DIMSE PACS.
    DicomWebToDimse,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Archive, Role::DimseToDicomWeb, Role::DicomWebToDimse];

    pub fn label(self) -> &'static str {
        match self {
            Role::Archive => "Archive",
            Role::DimseToDicomWeb => "DIMSE -> DICOMweb gateway",
            Role::DicomWebToDimse => "DICOMweb -> DIMSE gateway",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Role::Archive => "Receives over DIMSE and DICOMweb and stores everything in a local folder.",
            Role::DimseToDicomWeb => "Answers modalities over DIMSE and relays to a DICOMweb server.",
            Role::DicomWebToDimse => "Serves DICOMweb clients from a DIMSE PACS.",
        }
    }

    /// The new instance runs a DIMSE SCP.
    pub fn has_scp(self) -> bool {
        matches!(self, Role::Archive | Role::DimseToDicomWeb)
    }

    /// The new instance runs a DICOMweb listener.
    pub fn has_dicomweb(self) -> bool {
        matches!(self, Role::Archive | Role::DicomWebToDimse)
    }

    /// The default instance name for this role.
    fn base_name(self) -> &'static str {
        match self {
            Role::Archive => "archive",
            Role::DimseToDicomWeb | Role::DicomWebToDimse => "gateway",
        }
    }
}

/// The DIMSE PACS a [`Role::DicomWebToDimse`] instance relays to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PacsForm {
    pub ae_title: String,
    pub host: String,
    pub port: String,
}

/// Everything the wizard collects, as typed.
///
/// Numbers stay text: a field being edited is routinely not a number yet, and
/// [`check`] says so under the field instead of losing the keystroke.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewInstance {
    pub role: Role,
    /// File stem: the file is `<folder>/<stem>.toml`, the service is named
    /// after it.
    pub stem: String,
    /// The top-level `name`, shown on the instance's web pages.
    pub display_name: String,
    /// The SCP's AE title, or the calling AE title toward the PACS.
    pub ae_title: String,
    pub dimse_port: String,
    pub dicomweb_port: String,
    pub admin_port: String,
    /// Archive folder as typed; relative paths are relative to the folder.
    pub archive_dir: String,
    /// [`Role::DimseToDicomWeb`]: the DICOMweb server's base URL.
    pub backend_url: String,
    /// [`Role::DicomWebToDimse`]: the PACS.
    pub pacs: PacsForm,
    /// Optional web UI account. Both empty: no account.
    pub admin_user: String,
    pub admin_password: String,
}

impl NewInstance {
    /// Where this instance's file goes.
    pub fn path(&self, folder: &Path) -> PathBuf {
        folder.join(format!("{}.toml", self.stem.trim()))
    }

    /// The web UI's address, as the header comment and the tray show it.
    pub fn admin_url(&self) -> String {
        format!("http://{ADMIN_HOST}:{}/", self.admin_port.trim())
    }

    fn wants_account(&self) -> bool {
        !self.admin_user.trim().is_empty() || !self.admin_password.is_empty()
    }
}

// ── The world around it ───────────────────────────────────────────────────────

/// Another configuration in the deployment folder.
#[derive(Debug, Clone)]
pub struct Sibling {
    /// File stem.
    pub name: String,
    /// Loaded, so relative paths are already resolved.
    pub config: Arc<Config>,
}

/// What the new instance has to fit in with.
pub struct Neighbourhood {
    /// The deployment folder the file goes into.
    pub folder: PathBuf,
    /// The configurations already there that load. A broken one claims nothing
    /// it could be checked against; the tray shows its error on its own row.
    pub siblings: Vec<Sibling>,
    /// Stems of every config file in the folder, loading or not, so a name
    /// that differs from a broken file only in case is still refused.
    pub taken_stems: Vec<String>,
    /// Whether something on this machine holds this TCP port right now, for a
    /// listener that will bind `host`.
    pub port_in_use: PortProbe,
}

/// Whether `(host, port)` is held on this machine; see [`port_in_use`].
pub type PortProbe = Box<dyn Fn(&str, u16) -> bool + Send + Sync>;

impl Neighbourhood {
    /// Ports claimed by the siblings, each with the instance that claims it.
    fn claims(&self) -> Vec<(&str, Listener)> {
        self.siblings
            .iter()
            .flat_map(|s| config::claimed_listeners(&s.config).into_iter().map(move |l| (s.name.as_str(), l)))
            .collect()
    }
}

/// Whether a TCP port is held on this machine, for a listener on `host`.
///
/// One wildcard bind is not enough to tell. Windows lets `0.0.0.0:8443` bind
/// next to another process's `127.0.0.1:8443`, while the gateway's own bind of
/// `127.0.0.1:8443` then fails. A wildcard listener next to a loopback one also
/// starts, but local clients reach the other program. So the address the
/// listener will use, the wildcard and loopback are each tried, and any one in
/// use counts.
///
/// Only "address in use" counts. A port below 1024 refused for lack of
/// privilege is a separate finding, not evidence that someone holds it.
pub fn port_in_use(host: &str, port: u16) -> bool {
    let held = |h: &str| match std::net::TcpListener::bind((h, port)) {
        Ok(_) => false,
        Err(e) => e.kind() == std::io::ErrorKind::AddrInUse,
    };
    held(host) || held(NETWORK_HOST) || held(ADMIN_HOST)
}

/// What the service manager knows about the name the new instance would get.
///
/// The service name is derived from the stem alone, so a service of this name
/// may already exist for a file in another folder (on Windows the name is
/// machine-wide).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCheck {
    /// Not asked yet, or the answer is still coming.
    Unknown,
    /// No service of this name.
    Free,
    /// Installed for exactly this file — left over from a file of the same
    /// name that was deleted. Installing re-registers it.
    SameFile,
    /// Installed for another file, or one that cannot be read back.
    Elsewhere(Option<PathBuf>),
}

impl ServiceCheck {
    /// Classify a status for the config path the new instance will have.
    pub fn from_status(installed: bool, config: Option<&Path>, target: &Path) -> Self {
        if !installed {
            return ServiceCheck::Free;
        }
        match config {
            Some(c) if same_path(c, target) => ServiceCheck::SameFile,
            other => ServiceCheck::Elsewhere(other.map(Path::to_path_buf)),
        }
    }
}

// ── Findings ──────────────────────────────────────────────────────────────────

/// The field a finding is about, so the dialog can put it under that field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Field {
    Name,
    AeTitle,
    DimsePort,
    DicomWebPort,
    AdminPort,
    ArchiveDir,
    BackendUrl,
    PacsAeTitle,
    PacsHost,
    PacsPort,
    Account,
    /// The configuration as a whole: what `config::validate` says.
    Form,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub field: Field,
    pub text: String,
}

/// Errors block creation, warnings inform.
#[derive(Debug, Clone, Default)]
pub struct Findings {
    pub errors: Vec<Finding>,
    pub warnings: Vec<Finding>,
}

impl Findings {
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn error(&self, field: Field) -> Option<&str> {
        self.errors.iter().find(|f| f.field == field).map(|f| f.text.as_str())
    }

    pub fn warnings_for(&self, field: Field) -> impl Iterator<Item = &str> {
        self.warnings.iter().filter(move |f| f.field == field).map(|f| f.text.as_str())
    }

    fn err(&mut self, field: Field, text: impl Into<String>) {
        self.errors.push(Finding { field, text: text.into() });
    }

    fn warn(&mut self, field: Field, text: impl Into<String>) {
        self.warnings.push(Finding { field, text: text.into() });
    }

    fn has_error(&self, field: Field) -> bool {
        self.errors.iter().any(|f| f.field == field)
    }
}

// ── Proposal ──────────────────────────────────────────────────────────────────

/// A form for `role` that passes [`check`] in the usual case: a free name,
/// free ports and an archive folder of its own.
pub fn proposal(role: Role, n: &Neighbourhood) -> NewInstance {
    let stem = free_stem(role.base_name(), n);
    let mut form = NewInstance { role, ..NewInstance::default() };
    apply_name(&mut form, &stem);
    repropose_ports(&mut form, n);
    form
}

/// Set the name and everything derived from it.
pub fn apply_name(form: &mut NewInstance, stem: &str) {
    form.stem = stem.to_string();
    form.display_name = stem.to_string();
    form.ae_title = ae_title_for(stem);
    form.archive_dir = archive_dir_for(stem);
}

/// The AE title a name suggests: upper case, the AE repertoire, 16 characters.
pub fn ae_title_for(stem: &str) -> String {
    stem.chars()
        .filter(|c| c.is_ascii_graphic() && *c != '\\')
        .map(|c| c.to_ascii_uppercase())
        .take(16)
        .collect()
}

/// The archive folder a name suggests, relative to the deployment folder.
pub fn archive_dir_for(stem: &str) -> String {
    format!("./{stem}-data")
}

/// Fill every empty port field the role uses with the first free value.
///
/// "Free" means: no sibling claims it in a way that collides, nothing on this
/// machine holds it, and no other field of this form already took it.
pub fn repropose_ports(form: &mut NewInstance, n: &Neighbourhood) {
    let claims = n.claims();
    // Ports this form already holds stay where they are, and are not proposed
    // a second time.
    let mut taken: Vec<Listener> = form_listeners(form).into_iter().map(|(_, l)| l).collect();

    let mut pick = |default: u16, host: &str| -> String {
        let mut port = default;
        loop {
            let candidate = Listener { what: "", host: host.into(), port };
            let clashes = claims.iter().any(|(_, l)| l.collides_with(&candidate))
                || taken.iter().any(|l| l.collides_with(&candidate));
            if !clashes && !(n.port_in_use)(host, port) {
                taken.push(candidate);
                return port.to_string();
            }
            match port.checked_add(1) {
                Some(next) => port = next,
                None => return default.to_string(),
            }
        }
    };

    if form.role.has_scp() && form.dimse_port.trim().is_empty() {
        form.dimse_port = pick(DEFAULT_DIMSE_PORT, NETWORK_HOST);
    }
    if form.role.has_dicomweb() && form.dicomweb_port.trim().is_empty() {
        form.dicomweb_port = pick(DEFAULT_DICOMWEB_PORT, NETWORK_HOST);
    }
    if form.admin_port.trim().is_empty() {
        form.admin_port = pick(DEFAULT_ADMIN_PORT, ADMIN_HOST);
    }
}

fn free_stem(base: &str, n: &Neighbourhood) -> String {
    let taken = |stem: &str| {
        n.taken_stems.iter().any(|t| t.eq_ignore_ascii_case(stem)) || n.folder.join(format!("{stem}.toml")).exists()
    };
    if !taken(base) {
        return base.to_string();
    }
    (2..)
        .map(|i| format!("{base}{i}"))
        .find(|s| !taken(s))
        .expect("an unbounded range always yields a free name")
}

// ── Checks ────────────────────────────────────────────────────────────────────

/// Everything wrong with `form`, field by field, and then what the gateway's
/// own `validate` says about the file it would produce.
pub fn check(form: &NewInstance, n: &Neighbourhood, service: &ServiceCheck) -> Findings {
    let mut f = Findings::default();

    check_name(form, n, service, &mut f);
    check_ae(form, n, &mut f);
    check_ports(form, n, &mut f);
    if form.role == Role::Archive {
        check_archive_dir(form, n, &mut f);
    }
    if form.role == Role::DimseToDicomWeb {
        check_backend_url(form, &mut f);
    }
    if form.role == Role::DicomWebToDimse {
        check_pacs(form, &mut f);
    }
    check_account(form, &mut f);

    // The real check, once the fields are sound: the same path a save in the
    // web UI and the gateway's startup take. When the field checks pass this
    // should never fail; a test holds every role to that.
    if f.is_ok() {
        let path = form.path(&n.folder);
        match render_with_hash(form, Some("$argon2id$placeholder")).and_then(|text| validate_text(&text, &path)) {
            Ok(()) => {}
            Err(e) => f.err(Field::Form, format!("{e:#}")),
        }
    }
    f
}

fn check_name(form: &NewInstance, n: &Neighbourhood, service: &ServiceCheck, f: &mut Findings) {
    let stem = form.stem.trim();
    if stem.is_empty() {
        f.err(Field::Name, "A name is required.");
        return;
    }
    if !stem.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        f.err(Field::Name, "Use letters, digits, '.', '_' and '-' only: the name becomes the file and the service name.");
        return;
    }
    if stem.starts_with(['.', '-']) || stem.ends_with(['.', '-']) {
        f.err(Field::Name, "The name cannot start or end with '.' or '-'.");
        return;
    }
    if stem.len() > 180 {
        f.err(Field::Name, "The name is longer than 180 characters.");
        return;
    }
    // Service names compare without case on Windows, and systemd units would
    // be two files differing only in case: either is a trap.
    if let Some(other) = n.taken_stems.iter().find(|t| t.eq_ignore_ascii_case(stem)) {
        f.err(Field::Name, format!("{other}.toml is already in this folder."));
        return;
    }
    let path = form.path(&n.folder);
    if path.exists() {
        f.err(Field::Name, format!("{} already exists.", path.display()));
        return;
    }
    match service {
        ServiceCheck::Unknown | ServiceCheck::Free => {}
        ServiceCheck::SameFile => f.warn(
            Field::Name,
            "A service for this file is still installed from an earlier one; installing re-registers it.",
        ),
        ServiceCheck::Elsewhere(Some(other)) => f.err(
            Field::Name,
            format!("A service with this name is already installed for {}. Choose another name.", other.display()),
        ),
        ServiceCheck::Elsewhere(None) => {
            f.err(Field::Name, "A service with this name is already installed. Choose another name.")
        }
    }
}

fn check_ae(form: &NewInstance, n: &Neighbourhood, f: &mut Findings) {
    if let Err(e) = check_ae_title(&form.ae_title) {
        f.err(Field::AeTitle, e);
        return;
    }
    if !form.role.has_scp() {
        return;
    }
    let ae = form.ae_title.trim();
    for s in &n.siblings {
        if s.config.frontend.mode != FrontendMode::DicomWeb && s.config.frontend.scp.ae_title.trim() == ae {
            f.warn(
                Field::AeTitle,
                format!("{} answers as {ae} too; modalities and PACS tell instances apart by AE title.", s.name),
            );
        }
    }
}

/// The form's own listeners, with their fields, as far as they parse.
fn form_listeners(form: &NewInstance) -> Vec<(Field, Listener)> {
    let mut out = Vec::new();
    let mut push = |field: Field, what: &'static str, host: &str, text: &str| {
        if let Ok(port) = text.trim().parse::<u16>() {
            out.push((field, Listener { what, host: host.into(), port }));
        }
    };
    if form.role.has_scp() {
        push(Field::DimsePort, "DIMSE port", NETWORK_HOST, &form.dimse_port);
    }
    if form.role.has_dicomweb() {
        push(Field::DicomWebPort, "DICOMweb port", NETWORK_HOST, &form.dicomweb_port);
    }
    push(Field::AdminPort, "Web UI port", ADMIN_HOST, &form.admin_port);
    out
}

fn check_ports(form: &NewInstance, n: &Neighbourhood, f: &mut Findings) {
    let mut fields = vec![(Field::AdminPort, &form.admin_port)];
    if form.role.has_scp() {
        fields.push((Field::DimsePort, &form.dimse_port));
    }
    if form.role.has_dicomweb() {
        fields.push((Field::DicomWebPort, &form.dicomweb_port));
    }
    for (field, text) in &fields {
        match text.trim().parse::<u16>() {
            Err(_) => f.err(*field, "A port is a number from 1 to 65535."),
            Ok(0) => f.err(*field, "Port 0 picks a random port; give a fixed one so clients can find it."),
            Ok(p) if p < 1024 && cfg!(unix) => {
                f.err(*field, "Ports below 1024 need root; the service runs as your user.")
            }
            Ok(_) => {}
        }
    }

    let own = form_listeners(form);
    for (i, (field, first)) in own.iter().enumerate() {
        if f.has_error(*field) {
            continue;
        }
        if let Some((_, second)) = own[..i].iter().find(|(_, l)| l.collides_with(first)) {
            f.err(*field, format!("Also used for the {}.", second.what));
        }
    }

    let claims = n.claims();
    for (field, mine) in &own {
        if f.has_error(*field) {
            continue;
        }
        if let Some((name, theirs)) = claims.iter().find(|(_, l)| l.collides_with(mine)) {
            f.err(*field, format!("Port {} is taken by {name} ({}).", mine.port, theirs.what));
        } else if (n.port_in_use)(&mine.host, mine.port) {
            f.warn(
                *field,
                format!(
                    "Port {} is in use on this machine by a program outside this folder. \
                     The instance cannot start while it is.",
                    mine.port
                ),
            );
        }
    }
}

fn check_archive_dir(form: &NewInstance, n: &Neighbourhood, f: &mut Findings) {
    let typed = form.archive_dir.trim();
    if typed.is_empty() {
        f.err(Field::ArchiveDir, "An archive folder is required.");
        return;
    }
    let dir = resolve_archive_dir(&n.folder, typed);
    if same_path(&dir, &n.folder) {
        f.err(Field::ArchiveDir, "Use a folder of its own, not the deployment folder itself.");
        return;
    }

    for s in &n.siblings {
        let Some(theirs) = s.config.archive.as_ref().filter(|_| s.config.backend.mode == BackendMode::Archive) else {
            continue;
        };
        let theirs = normalize(&theirs.dir);
        if same_path(&dir, &theirs) {
            f.err(Field::ArchiveDir, format!("{} already stores its archive there.", s.name));
            return;
        }
        if starts_with(&dir, &theirs) || starts_with(&theirs, &dir) {
            f.err(
                Field::ArchiveDir,
                format!("Overlaps {}'s archive ({}): two archives in one tree corrupt each other.", s.name, theirs.display()),
            );
            return;
        }
    }

    if dir.exists() {
        if !dir.is_dir() {
            f.err(Field::ArchiveDir, format!("{} is a file, not a folder.", dir.display()));
            return;
        }
        let empty = std::fs::read_dir(&dir).map(|mut d| d.next().is_none()).unwrap_or(false);
        if !empty {
            if dir.join("archive.db").is_file() {
                f.warn(
                    Field::ArchiveDir,
                    "This folder already holds an archive; the new instance will serve what is in it.",
                );
            } else if holds_dicom_files(&dir) {
                f.warn(
                    Field::ArchiveDir,
                    "This folder holds DICOM files but no archive yet. Its .dcm files are indexed at first start \
                     and are managed by this archive from then on: deleting or changing a patient there changes them.",
                );
            } else {
                f.err(
                    Field::ArchiveDir,
                    "This folder is not empty and holds neither an archive nor .dcm files. Choose an empty or new folder.",
                );
                return;
            }
        }
    }

    if !same_volume(&dir, &n.folder) {
        f.warn(
            Field::ArchiveDir,
            "The archive is on another drive than the configuration. That works, but back up both.",
        );
    }
}

/// How many directory entries `holds_dicom_files` looks at before giving up:
/// the check runs on every edit of the wizard form, so a huge tree without a
/// `.dcm` near the top must not stall it.
const DICOM_PROBE_LIMIT: usize = 10_000;

/// Whether `dir` holds a file the archive's startup reconcile would index: a
/// `*.dcm` file anywhere below it (the same, case-sensitive rule as
/// `walk_dcm_files` in `archive/reconcile.rs`). Stops at the first one found.
fn holds_dicom_files(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > DICOM_PROBE_LIMIT {
                return false;
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("dcm") {
                return true;
            }
        }
    }
    false
}

fn check_backend_url(form: &NewInstance, f: &mut Findings) {
    let url = form.backend_url.trim();
    if url.is_empty() {
        f.err(Field::BackendUrl, "The DICOMweb server's base URL is required, e.g. http://pacs:8080/dicomweb.");
        return;
    }
    match reqwest::Url::parse(url) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()) => {}
        Ok(_) => f.err(Field::BackendUrl, "Use an http:// or https:// URL with a host."),
        Err(e) => f.err(Field::BackendUrl, format!("Not a URL: {e}.")),
    }
}

fn check_pacs(form: &NewInstance, f: &mut Findings) {
    if let Err(e) = check_ae_title(&form.pacs.ae_title) {
        f.err(Field::PacsAeTitle, e);
    }
    let host = form.pacs.host.trim();
    if host.is_empty() {
        f.err(Field::PacsHost, "The PACS host is required.");
    } else if host.contains(char::is_whitespace) {
        f.err(Field::PacsHost, "A host name has no spaces.");
    }
    match form.pacs.port.trim().parse::<u16>() {
        Ok(0) | Err(_) => f.err(Field::PacsPort, "A port is a number from 1 to 65535."),
        Ok(_) => {}
    }
}

fn check_account(form: &NewInstance, f: &mut Findings) {
    if !form.wants_account() {
        return;
    }
    if form.admin_user.trim().is_empty() {
        f.err(Field::Account, "A password needs a user name.");
    } else if form.admin_password.is_empty() {
        f.err(Field::Account, "A user name needs a password.");
    } else if form.admin_password.chars().count() < MIN_PASSWORD_LEN {
        f.err(Field::Account, format!("Use at least {MIN_PASSWORD_LEN} characters."));
    }
}

/// Parse and validate a rendered file as the gateway would at startup.
fn validate_text(text: &str, path: &Path) -> Result<()> {
    let mut cfg: Config = toml::from_str(text).context("The result is not a valid configuration")?;
    config::resolve_paths(&mut cfg, path);
    config::validate(&cfg)
}

// ── Rendering ─────────────────────────────────────────────────────────────────

/// The file the wizard writes, with the admin password hashed.
///
/// Comments say what each section is for and where to go next, because this
/// is the file the operator later opens with the tray's Edit button.
pub fn render(form: &NewInstance) -> Result<String> {
    let hash = if form.wants_account() { Some(hash_password(&form.admin_password)?) } else { None };
    render_with_hash(form, hash.as_deref())
}

fn render_with_hash(form: &NewInstance, hash: Option<&str>) -> Result<String> {
    let q = |s: &str| toml_edit::Value::from(s.trim()).to_string();
    let port = |s: &str| -> Result<u16> { s.trim().parse().map_err(|_| anyhow!("{s:?} is not a port")) };

    let mut out = String::new();
    out.push_str(&format!(
        "# Created by the tray's New-instance wizard on {}.\n\
         # Only what a first start needs is set here; everything else is at its\n\
         # default. Change further settings in the web UI: {}\n\n",
        chrono::Local::now().format("%Y-%m-%d"),
        form.admin_url()
    ));

    let display = form.display_name.trim();
    if !display.is_empty() {
        out.push_str(&format!("name = {}\n\n", q(display)));
    }

    out.push_str("[frontend]\n");
    match form.role {
        Role::Archive => out.push_str("# Receives over DIMSE and DICOMweb.\nmode = \"both\"\n\n"),
        Role::DimseToDicomWeb => out.push_str("# Answers modalities over DIMSE.\nmode = \"dimse\"\n\n"),
        Role::DicomWebToDimse => out.push_str("# Serves DICOMweb clients.\nmode = \"dicom_web\"\n\n"),
    }

    if form.role.has_scp() {
        out.push_str(&format!(
            "[frontend.scp]\nae_title = {}\nhost = \"{NETWORK_HOST}\"\nport = {}\n\n",
            q(&form.ae_title),
            port(&form.dimse_port)?
        ));
    }
    if form.role.has_dicomweb() {
        out.push_str(&format!(
            "[frontend.dicomweb]\nbind_addr = \"{NETWORK_HOST}:{}\"\n\n",
            port(&form.dicomweb_port)?
        ));
    }

    match form.role {
        Role::Archive => {
            out.push_str("[backend]\nmode = \"archive\"\n\n");
            out.push_str(&format!(
                "[archive]\n# Where received instances are stored; relative to this file.\ndir = {}\n\n",
                q(&form.archive_dir)
            ));
        }
        Role::DimseToDicomWeb => {
            out.push_str("[backend]\nmode = \"dicom_web\"\n\n");
            out.push_str(&format!("[dicomweb]\n# The DICOMweb server everything is relayed to.\nbase_url = {}\n\n", q(&form.backend_url)));
        }
        Role::DicomWebToDimse => {
            out.push_str("[backend]\nmode = \"dimse\"\n\n");
            out.push_str(&format!(
                "[dimse_client]\n# The PACS everything is relayed to.\nhost = {}\nport = {}\n\
                 calling_ae_title = {}\ncalled_ae_title = {}\n\n",
                q(&form.pacs.host),
                port(&form.pacs.port)?,
                q(&form.ae_title),
                q(&form.pacs.ae_title)
            ));
        }
    }

    out.push_str(
        "[log]\n# Write the log to files in `logs` next to this file, so it\n\
         # survives a restart and can be read when something went wrong.\nfile = true\n\n",
    );

    out.push_str(&format!(
        "[admin]\n# The web UI, on this machine only. Serving it on the network needs\n\
         # TLS and an account; see the manual's TLS chapter.\nenabled = true\n\
         bind_addr = \"{ADMIN_HOST}:{}\"\n",
        port(&form.admin_port)?
    ));

    if let Some(hash) = hash {
        out.push_str(&format!("\n[[admin.users]]\nname = {}\npassword_hash = {}\n", q(&form.admin_user), q(hash)));
    }

    Ok(out)
}

/// Hash a password into an argon2id PHC string with a fresh salt.
///
/// The same parameters as the admin UI's own `hash_password`, which verifies
/// it: `Argon2::default()`. That one lives in the gateway binary, which the
/// tray does not link.
fn hash_password(password: &str) -> Result<String> {
    use argon2::{password_hash::PasswordHasher, Argon2};
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("cannot hash password: {e}"))
}

// ── Creation ──────────────────────────────────────────────────────────────────

/// Check once more, then create the archive folder and write the file.
///
/// The file is created, never overwritten: one that appeared since the check
/// is left alone and reported. If the write fails, a folder this call created
/// is removed again, so a failed attempt leaves nothing behind.
pub fn create(form: &NewInstance, n: &Neighbourhood, service: &ServiceCheck) -> Result<PathBuf> {
    let findings = check(form, n, service);
    if let Some(first) = findings.errors.first() {
        return Err(anyhow!("{}", first.text));
    }

    let text = render(form)?;
    let path = form.path(&n.folder);

    let mut created_dir = None;
    if form.role == Role::Archive {
        let dir = resolve_archive_dir(&n.folder, form.archive_dir.trim());
        if !dir.exists() {
            std::fs::create_dir_all(&dir).with_context(|| format!("Cannot create {}", dir.display()))?;
            created_dir = Some(dir.clone());
        }
        // The service writes here, not this process; but a folder this
        // process cannot write is one the operator's own service, which runs
        // as them, cannot write either.
        let probe = dir.join(".dicom-gateway-write-test");
        let writable = std::fs::write(&probe, b"").and_then(|()| std::fs::remove_file(&probe));
        if let Err(e) = writable {
            remove_created(created_dir.as_deref());
            return Err(anyhow!("Cannot write to {}: {e}", dir.display()));
        }
    }

    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut file| file.write_all(text.as_bytes()).and_then(|()| file.sync_all()));
    if let Err(e) = written {
        remove_created(created_dir.as_deref());
        return Err(anyhow!("Cannot write {}: {e}", path.display()));
    }
    Ok(path)
}

fn remove_created(dir: Option<&Path>) {
    if let Some(dir) = dir {
        let _ = std::fs::remove_dir(dir);
    }
}

// ── Paths ─────────────────────────────────────────────────────────────────────

/// The archive folder as the gateway will resolve it, made absolute.
pub fn resolve_archive_dir(folder: &Path, typed: &str) -> PathBuf {
    let typed = Path::new(typed);
    normalize(&if typed.is_absolute() { typed.to_path_buf() } else { folder.join(typed) })
}

/// Remove `.` and `..` lexically; symlinks are not followed, as a folder that
/// does not exist yet has none to follow.
fn normalize(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn same_path(a: &Path, b: &Path) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    if cfg!(windows) {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

fn starts_with(inner: &Path, outer: &Path) -> bool {
    if cfg!(windows) {
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        lower(inner).starts_with(lower(outer))
    } else {
        inner.starts_with(outer)
    }
}

/// Whether two paths are on one volume, as far as can be told for a folder
/// that may not exist yet: its nearest existing ancestor stands in for it.
fn same_volume(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let prefix = |p: &Path| match p.components().next() {
            Some(Component::Prefix(pre)) => Some(pre.as_os_str().to_string_lossy().to_lowercase()),
            _ => None,
        };
        prefix(&normalize(a)) == prefix(&normalize(b))
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let dev = |p: &Path| {
            normalize(p).ancestors().find_map(|anc| std::fs::metadata(anc).ok()).map(|m| m.dev())
        };
        match (dev(a), dev(b)) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (a, b);
        true
    }
}

/// Stems already used in a folder, from every `*.toml` there.
pub fn stems_in(folder: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut seen = HashSet::new();
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("toml")))
        .filter_map(|p| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .filter(|s| seen.insert(s.to_lowercase()))
        .collect()
}

/// Write a folder path back the way the form shows it: relative to the
/// deployment folder when it lies inside it, so the two can move together.
pub fn display_archive_dir(folder: &Path, picked: &Path) -> String {
    let picked = normalize(picked);
    let folder = normalize(folder);
    match picked.strip_prefix(&folder) {
        Ok(rel) if !rel.as_os_str().is_empty() => {
            let rel: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
            format!("./{}", rel.join("/"))
        }
        _ => picked.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hood(folder: &Path, siblings: &[(&str, &str)], busy: &'static [u16]) -> Neighbourhood {
        let siblings = siblings
            .iter()
            .map(|(name, body)| {
                let path = folder.join(format!("{name}.toml"));
                std::fs::write(&path, body).expect("write sibling");
                Sibling { name: name.to_string(), config: Arc::new(config::load(&path).expect("sibling loads")) }
            })
            .collect();
        Neighbourhood {
            folder: folder.to_path_buf(),
            siblings,
            taken_stems: stems_in(folder),
            port_in_use: Box::new(move |_, p| busy.contains(&p)),
        }
    }

    const ARCHIVE_DEFAULTS: &str = "[frontend]\nmode = \"both\"\n\n[frontend.scp]\nae_title = \"ARCHIVE\"\nport = 11112\n\n\
         [frontend.dicomweb]\nbind_addr = \"0.0.0.0:8080\"\n\n[backend]\nmode = \"archive\"\n\n\
         [archive]\ndir = \"./archive-data\"\n\n[admin]\nenabled = true\nbind_addr = \"127.0.0.1:8443\"\n";

    fn ok(form: &NewInstance, n: &Neighbourhood) -> Findings {
        let f = check(form, n, &ServiceCheck::Free);
        assert!(f.is_ok(), "unexpected errors: {:?}", f.errors);
        f
    }

    #[test]
    fn an_empty_folder_gets_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let form = proposal(Role::Archive, &n);
        assert_eq!(form.stem, "archive");
        assert_eq!(form.ae_title, "ARCHIVE");
        assert_eq!(form.archive_dir, "./archive-data");
        assert_eq!((form.dimse_port.as_str(), form.dicomweb_port.as_str(), form.admin_port.as_str()), ("11112", "8080", "8443"));
        ok(&form, &n);
    }

    #[test]
    fn a_second_instance_moves_out_of_the_way() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[("archive", ARCHIVE_DEFAULTS)], &[]);
        let form = proposal(Role::Archive, &n);
        assert_eq!(form.stem, "archive2");
        assert_eq!((form.dimse_port.as_str(), form.dicomweb_port.as_str(), form.admin_port.as_str()), ("11113", "8081", "8444"));
        assert_eq!(form.archive_dir, "./archive2-data");
        ok(&form, &n);
    }

    #[test]
    fn a_port_in_use_is_skipped_and_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[8080, 8081]);
        let mut form = proposal(Role::Archive, &n);
        assert_eq!(form.dicomweb_port, "8082");

        form.dicomweb_port = "8080".into();
        let f = ok(&form, &n);
        assert_eq!(f.warnings_for(Field::DicomWebPort).count(), 1);
    }

    #[test]
    fn a_port_held_on_loopback_only_is_in_use() {
        // The case that slipped through a wildcard-only probe on Windows: the
        // other program holds 127.0.0.1, and 0.0.0.0 still binds.
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        assert!(port_in_use(ADMIN_HOST, port));
        assert!(port_in_use(NETWORK_HOST, port));
        drop(held);
        assert!(!port_in_use(ADMIN_HOST, port));
    }

    #[test]
    fn every_role_proposes_a_configuration_that_validates() {
        for role in Role::ALL {
            let dir = tempfile::tempdir().unwrap();
            let n = hood(dir.path(), &[], &[]);
            let mut form = proposal(role, &n);
            form.backend_url = "http://pacs.example.org:8080/dicomweb".into();
            form.pacs = PacsForm { ae_title: "PACS".into(), host: "pacs.example.org".into(), port: "104".into() };
            for stem in ["site-1.prod", "a_b"] {
                apply_name(&mut form, stem);
                form.archive_dir = "./with space/data".into();
                ok(&form, &n);
                let text = render(&form).unwrap();
                validate_text(&text, &form.path(dir.path())).unwrap_or_else(|e| panic!("{role:?}: {e:#}\n{text}"));
            }
        }
    }

    #[test]
    fn name_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Broken.toml"), "[frontend\n").unwrap();
        let n = hood(dir.path(), &[("archive", ARCHIVE_DEFAULTS)], &[]);
        let mut form = proposal(Role::Archive, &n);

        for (stem, expect) in [
            ("", "required"),
            ("my site", "letters"),
            (".hidden", "start or end"),
            ("archive", "already in this folder"),
            ("broken", "Broken.toml"),
        ] {
            form.stem = stem.into();
            let f = check(&form, &n, &ServiceCheck::Free);
            let e = f.error(Field::Name).unwrap_or_else(|| panic!("{stem:?} should be refused"));
            assert!(e.contains(expect), "{stem:?}: {e}");
        }
    }

    #[test]
    fn a_service_installed_elsewhere_blocks_the_name() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let form = proposal(Role::Archive, &n);
        let other = PathBuf::from("/elsewhere/archive.toml");

        let f = check(&form, &n, &ServiceCheck::Elsewhere(Some(other.clone())));
        assert!(f.error(Field::Name).unwrap().contains(&other.display().to_string()));

        let f = check(&form, &n, &ServiceCheck::SameFile);
        assert!(f.is_ok());
        assert_eq!(f.warnings_for(Field::Name).count(), 1);
    }

    #[test]
    fn service_check_classifies_status() {
        let target = Path::new("/srv/gw/archive.toml");
        assert_eq!(ServiceCheck::from_status(false, None, target), ServiceCheck::Free);
        assert_eq!(ServiceCheck::from_status(true, Some(target), target), ServiceCheck::SameFile);
        assert_eq!(ServiceCheck::from_status(true, None, target), ServiceCheck::Elsewhere(None));
    }

    #[test]
    fn ae_title_errors_and_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[("archive", ARCHIVE_DEFAULTS)], &[]);
        let mut form = proposal(Role::Archive, &n);

        form.ae_title = "THIS-IS-SEVENTEEN".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::AeTitle).is_some());

        form.ae_title = "ARCHIVE".into();
        let f = ok(&form, &n);
        assert_eq!(f.warnings_for(Field::AeTitle).count(), 1);
    }

    #[test]
    fn port_errors() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[("archive", ARCHIVE_DEFAULTS)], &[]);
        let mut form = proposal(Role::Archive, &n);

        form.dimse_port = "11112".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::DimsePort).unwrap().contains("archive"));

        form.dimse_port = "x".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::DimsePort).is_some());

        form.dimse_port = "0".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::DimsePort).is_some());

        form.dimse_port = form.dicomweb_port.clone();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::DicomWebPort).unwrap().contains("DIMSE"));

        // The admin UI binds loopback only, and a sibling's wildcard DICOMweb
        // port covers loopback too.
        form.dimse_port = "11120".into();
        form.admin_port = "8080".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::AdminPort).is_some());
    }

    #[test]
    fn archive_folder_errors() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[("archive", ARCHIVE_DEFAULTS)], &[]);
        let mut form = proposal(Role::Archive, &n);

        for (typed, expect) in [
            ("", "required"),
            (".", "deployment folder"),
            ("./archive-data", "already stores"),
            ("./archive-data/inner", "Overlaps"),
            ("./archive-data/../archive-data", "already stores"),
        ] {
            form.archive_dir = typed.into();
            let f = check(&form, &n, &ServiceCheck::Free);
            let e = f.error(Field::ArchiveDir).unwrap_or_else(|| panic!("{typed:?} should be refused"));
            assert!(e.contains(expect), "{typed:?}: {e}");
        }

        let full = dir.path().join("full");
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("notes.txt"), "x").unwrap();
        form.archive_dir = "./full".into();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::ArchiveDir).unwrap().contains("not empty"));

        // Upper-case `.DCM` is not what the reconcile indexes, so still refused.
        std::fs::write(full.join("IMG1.DCM"), "x").unwrap();
        assert!(check(&form, &n, &ServiceCheck::Free).error(Field::ArchiveDir).is_some());

        std::fs::write(full.join("archive.db"), "").unwrap();
        let f = ok(&form, &n);
        assert_eq!(f.warnings_for(Field::ArchiveDir).count(), 1);
    }

    #[test]
    fn a_folder_of_dicom_files_is_accepted_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let mut form = proposal(Role::Archive, &n);

        let nested = dir.path().join("prefilled").join("patient1").join("study1");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(dir.path().join("prefilled").join("readme.txt"), "x").unwrap();
        std::fs::write(nested.join("1.2.3.dcm"), "x").unwrap();
        form.archive_dir = "./prefilled".into();

        let f = ok(&form, &n);
        let warnings: Vec<_> = f.warnings_for(Field::ArchiveDir).collect();
        assert!(warnings.iter().any(|w| w.contains("indexed at first start")), "{warnings:?}");
    }

    #[test]
    fn backend_and_pacs_errors() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);

        let mut form = proposal(Role::DimseToDicomWeb, &n);
        for url in ["", "pacs:8080", "ftp://pacs/dicomweb"] {
            form.backend_url = url.into();
            assert!(check(&form, &n, &ServiceCheck::Free).error(Field::BackendUrl).is_some(), "{url:?}");
        }

        let mut form = proposal(Role::DicomWebToDimse, &n);
        form.pacs = PacsForm { ae_title: String::new(), host: "a b".into(), port: "0".into() };
        let f = check(&form, &n, &ServiceCheck::Free);
        assert!(f.error(Field::PacsAeTitle).is_some());
        assert!(f.error(Field::PacsHost).is_some());
        assert!(f.error(Field::PacsPort).is_some());
    }

    #[test]
    fn account_errors() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let mut form = proposal(Role::Archive, &n);

        for (user, pass) in [("ops", ""), ("", "longenough"), ("ops", "short")] {
            form.admin_user = user.into();
            form.admin_password = pass.into();
            assert!(check(&form, &n, &ServiceCheck::Free).error(Field::Account).is_some(), "{user:?}/{pass:?}");
        }
    }

    #[test]
    fn create_writes_a_loadable_file_and_its_archive_folder() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let form = proposal(Role::Archive, &n);

        let path = create(&form, &n, &ServiceCheck::Free).unwrap();
        assert_eq!(path, dir.path().join("archive.toml"));
        assert!(dir.path().join("archive-data").is_dir());

        let cfg = config::load(&path).unwrap();
        assert!(cfg.admin.enabled);
        assert_eq!(cfg.admin.browse_url().as_deref(), Some("http://127.0.0.1:8443/"));
        assert_eq!(cfg.archive.unwrap().dir, normalize(&dir.path().join("archive-data")));
        // Without a log file a service leaves nothing to read after the fact.
        assert!(cfg.log.file);
    }

    #[test]
    fn create_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let form = proposal(Role::Archive, &n);
        std::fs::write(form.path(dir.path()), "# mine\n").unwrap();

        assert!(create(&form, &n, &ServiceCheck::Free).is_err());
        assert_eq!(std::fs::read_to_string(form.path(dir.path())).unwrap(), "# mine\n");
    }

    #[test]
    fn the_account_is_written_hashed() {
        use argon2::{password_hash::{phc::PasswordHash, PasswordVerifier}, Argon2};

        let dir = tempfile::tempdir().unwrap();
        let n = hood(dir.path(), &[], &[]);
        let mut form = proposal(Role::Archive, &n);
        form.admin_user = "ops".into();
        form.admin_password = "correct horse".into();

        let path = create(&form, &n, &ServiceCheck::Free).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("correct horse"));

        let cfg = config::load(&path).unwrap();
        let user = &cfg.admin.users[0];
        assert_eq!(user.name, "ops");
        let parsed = PasswordHash::new(&user.password_hash).unwrap();
        assert!(Argon2::default().verify_password(b"correct horse", &parsed).is_ok());
    }

    #[test]
    fn a_picked_folder_inside_the_deployment_is_shown_relative() {
        let folder = Path::new(if cfg!(windows) { r"C:\deploy" } else { "/deploy" });
        assert_eq!(display_archive_dir(folder, &folder.join("data").join("a")), "./data/a");
        let outside = PathBuf::from(if cfg!(windows) { r"D:\archive" } else { "/mnt/archive" });
        assert_eq!(display_archive_dir(folder, &outside), outside.display().to_string());
    }
}
