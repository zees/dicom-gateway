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
//! Named pipe access control (Windows only).
//!
//! The default named pipe DACL grants read access to Everyone, which would
//! expose transfer metadata to any local account.  This replaces it with an
//! explicit, protected DACL.

use anyhow::{anyhow, Result};
use std::{iter::once, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::Win32::{
    Foundation::{LocalFree, ERROR_SUCCESS, HLOCAL},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            ConvertStringSidToSidW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        },
        LookupAccountNameW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, SID_NAME_USE,
    },
};

use dicom_gateway::observe_client::PIPE_CLIENT_ACCESS;

/// `D:P` — a protected DACL, so no inherited ACE can widen it — granting full
/// access to LocalSystem (`SY`), the Administrators group (`BA`) and the
/// object's owner (`OW`), and nothing to anyone else.
///
/// `OW` is the Owner Rights SID, which resolves to whoever created the pipe:
/// the account the instance itself runs as.  That covers a gateway started
/// interactively, but *not* the operator of a Windows service — which the SCM
/// runs as LocalSystem — so an unelevated tray or `attach` gets nothing from
/// these three.  [`observer_ace`] is what lets that operator in.
const BASE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";

/// Grant one further principal exactly the rights a client of the endpoint
/// needs — not `GA`, which would also carry `WRITE_DAC` and the right to create
/// further instances of the pipe name (see [`PIPE_CLIENT_ACCESS`]).
fn observer_ace(sid: &str) -> String {
    format!("(A;;0x{PIPE_CLIENT_ACCESS:08x};;;{sid})")
}

/// The pipe's DACL, optionally admitting one principal beyond the fixed three.
fn sddl(observer_sid: Option<&str>) -> String {
    match observer_sid {
        None => BASE_SDDL.to_string(),
        Some(sid) => format!("{BASE_SDDL}{}", observer_ace(sid)),
    }
}

pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

// The descriptor is a plain allocation that is only read by the OS while
// creating a pipe instance; it is freed exactly once, in `Drop`.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    /// `observer_sid` is a SID string (`S-1-…`) admitted alongside LocalSystem,
    /// the Administrators group and the pipe's owner; `None` grants nobody
    /// else.  Resolve a configured account name with [`resolve_sid`] first.
    pub fn new(observer_sid: Option<&str>) -> Result<Self> {
        Self::from_sddl(&sddl(observer_sid))
    }

    fn from_sddl(sddl: &str) -> Result<Self> {
        let wide: Vec<u16> = sddl.encode_utf16().chain(once(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();

        // SAFETY: `wide` is a NUL-terminated UTF-16 buffer that outlives the
        // call, and `descriptor` is a valid out-pointer.  On success the callee
        // allocates with LocalAlloc, which `Drop` releases.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 || descriptor.is_null() {
            return Err(anyhow!(
                "cannot build the observe pipe security descriptor from {sddl}: {}",
                std::io::Error::last_os_error()
            ));
        }

        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };

        Ok(Self { descriptor, attributes })
    }

    /// Pointer for `ServerOptions::create_with_security_attributes_raw`.
    ///
    /// Valid for as long as `self` is alive; the caller must not outlive it.
    pub fn attributes_ptr(&self) -> *mut std::ffi::c_void {
        &self.attributes as *const SECURITY_ATTRIBUTES as *mut std::ffi::c_void
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.descriptor.is_null() {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW
            // with LocalAlloc, freed exactly once here.
            unsafe { LocalFree(self.descriptor as HLOCAL) };
            self.descriptor = ptr::null_mut();
        }
    }
}

// ── Name resolution ───────────────────────────────────────────────────────────

/// SID string for an account or group name — `DOMAIN\user`, `.\Operators`,
/// `Remote Desktop Users` — or a SID passed straight through.
///
/// A literal SID is worth accepting because it is the one spelling that needs
/// no domain controller and survives an account being renamed.
pub fn resolve_sid(account: &str) -> Result<String> {
    let account = account.trim();
    if account.is_empty() {
        return Err(anyhow!("the account name is empty"));
    }

    if looks_like_a_sid(account) {
        return validate_sid(account);
    }

    let name: Vec<u16> = account.encode_utf16().chain(once(0)).collect();
    let mut sid_len: u32 = 0;
    let mut domain_len: u32 = 0;
    let mut kind: SID_NAME_USE = 0;

    // The first call only sizes the two buffers, and always reports failure.
    // SAFETY: `name` is NUL-terminated; the out-pointers are valid, and both
    // buffer pointers may be null while their sizes are zero.
    unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            ptr::null_mut(),
            &mut sid_len,
            ptr::null_mut(),
            &mut domain_len,
            &mut kind,
        )
    };
    if sid_len == 0 {
        return Err(anyhow!(
            "no such account or group: {account} ({})",
            std::io::Error::last_os_error()
        ));
    }

    // A SID is read as 32-bit sub-authorities, so the buffer has to be aligned
    // for `u32` rather than for bytes.
    let mut sid = vec![0u32; sid_len.div_ceil(4) as usize];
    let mut domain = vec![0u16; domain_len.max(1) as usize];

    // SAFETY: both buffers are now at least as large as the sizes the first
    // call reported, and are passed with those sizes.
    let ok = unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr() as PSID,
            &mut sid_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut kind,
        )
    };
    if ok == 0 {
        return Err(anyhow!(
            "cannot look up {account}: {}",
            std::io::Error::last_os_error()
        ));
    }

    // SAFETY: `sid` holds a SID the call just wrote, and outlives the read.
    unsafe { sid_to_string(sid.as_ptr() as PSID) }
}

/// SID string of the account that owns `path`.
///
/// Used as the default observer: the operator who deployed an instance owns its
/// configuration file, and anyone who owns that file already dictates
/// everything the service does — so admitting them to a read-only view of it
/// grants no authority they do not already hold.
pub fn owner_sid(path: &Path) -> Result<String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(once(0)).collect();
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();

    // SAFETY: `wide` is a NUL-terminated path; the two out-pointers are valid,
    // and the four we do not ask for are passed null as documented.  On success
    // `owner` points into `descriptor`, which is freed once, below.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(anyhow!(
            "cannot read the owner of {}: {}",
            path.display(),
            std::io::Error::from_raw_os_error(rc as i32)
        ));
    }

    // SAFETY: `owner` points into the descriptor, which is still alive.
    let sid = unsafe { sid_to_string(owner) };
    // SAFETY: allocated by GetNamedSecurityInfoW with LocalAlloc; `owner`
    // points into it and is not read again.
    unsafe { LocalFree(descriptor as HLOCAL) };
    sid
}

/// Cheap enough to try a lookup on anything else, so this only has to catch the
/// shape a SID string actually has.
fn looks_like_a_sid(account: &str) -> bool {
    let mut chars = account.chars();
    matches!(chars.next(), Some('S' | 's')) && chars.as_str().starts_with("-1-")
}

/// Reject a malformed SID here rather than at pipe creation, where the failure
/// would read as "cannot build the security descriptor".
fn validate_sid(account: &str) -> Result<String> {
    let wide: Vec<u16> = account.encode_utf16().chain(once(0)).collect();
    let mut sid: PSID = ptr::null_mut();

    // SAFETY: `wide` is NUL-terminated and `sid` is a valid out-pointer; on
    // success the callee allocates with LocalAlloc, freed immediately below.
    let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
    if ok == 0 || sid.is_null() {
        return Err(anyhow!(
            "not a valid SID: {account} ({})",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: allocated just above, freed exactly once.
    unsafe { LocalFree(sid as HLOCAL) };
    Ok(account.to_string())
}

/// # Safety
///
/// `sid` must point at a valid SID that stays alive for the call.
unsafe fn sid_to_string(sid: PSID) -> Result<String> {
    let mut raw: *mut u16 = ptr::null_mut();

    // SAFETY: the caller guarantees `sid`; `raw` is a valid out-pointer, and on
    // success the callee allocates with LocalAlloc.
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut raw) };
    if ok == 0 || raw.is_null() {
        return Err(anyhow!(
            "cannot format a SID: {}",
            std::io::Error::last_os_error()
        ));
    }

    // SAFETY: the callee returns a NUL-terminated UTF-16 string.
    let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
    // SAFETY: `len` counted the elements before the terminator.
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });

    // SAFETY: allocated just above, freed exactly once.
    unsafe { LocalFree(raw as HLOCAL) };
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The account running these tests, as `DOMAIN\name`. Not `USERNAME`: for a
    /// service running as LocalSystem (our CI runner) that is the machine's own
    /// account, which has no SID to resolve.
    fn current_user() -> String {
        let whoami = Path::new(&std::env::var_os("SystemRoot").expect("SystemRoot")).join(r"System32\whoami.exe");
        let out = std::process::Command::new(whoami).output().expect("whoami runs");
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn without_an_observer_the_dacl_is_the_fixed_three() {
        assert_eq!(sddl(None), BASE_SDDL);
        PipeSecurity::new(None).expect("the base descriptor must be valid");
    }

    #[test]
    fn an_observer_is_appended_and_still_parses() {
        let sid = "S-1-5-21-1-2-3-1000";
        let built = sddl(Some(sid));

        assert!(built.starts_with(BASE_SDDL), "{built}");
        assert!(built.ends_with(&format!("(A;;0x00100083;;;{sid})")), "{built}");
        // An ACE Windows rejects would take the whole endpoint down with it.
        PipeSecurity::new(Some(sid)).expect("the observer descriptor must be valid");
    }

    #[test]
    fn the_observer_ace_withholds_the_rights_a_client_does_not_need() {
        // Named individually because each is a way to take the endpoint over
        // rather than read it: rewriting the DACL, and creating a further
        // instance of the pipe name to answer clients in the service's place.
        const WRITE_DAC: u32 = 0x0004_0000;
        const FILE_CREATE_PIPE_INSTANCE: u32 = 0x0000_0004;

        assert_eq!(PIPE_CLIENT_ACCESS & WRITE_DAC, 0);
        assert_eq!(PIPE_CLIENT_ACCESS & FILE_CREATE_PIPE_INSTANCE, 0);
    }

    #[test]
    fn a_sid_literal_needs_no_lookup() {
        assert_eq!(resolve_sid("S-1-5-18").expect("well-known SID"), "S-1-5-18");
        assert_eq!(resolve_sid("  S-1-5-18  ").expect("trimmed"), "S-1-5-18");
        assert!(resolve_sid("S-1-not-a-sid").is_err());
    }

    #[test]
    fn an_account_name_resolves_to_its_sid() {
        let sid = resolve_sid(&current_user()).expect("the current user must resolve");
        assert!(sid.starts_with("S-1-"), "{sid}");
    }

    #[test]
    fn an_unknown_account_is_reported_not_ignored() {
        assert!(resolve_sid("no-such-account-9c1f4b").is_err());
        assert!(resolve_sid("   ").is_err());
    }

    #[test]
    fn a_files_owner_resolves() {
        let file = tempfile::NamedTempFile::new().expect("temp file");

        let sid = owner_sid(file.path()).expect("owner of a file we just created");
        assert!(sid.starts_with("S-1-"), "{sid}");
    }

    #[test]
    fn a_missing_file_has_no_owner_to_default_to() {
        assert!(owner_sid(Path::new(r"C:\no\such\dicom-gateway\config.toml")).is_err());
    }

    /// The mask in the ACE and the mask the client opens with are two halves of
    /// one decision, so they are tested together, against a real pipe whose
    /// DACL admits nobody *but* the observer — no `SY`, `BA` or `OW` to fall
    /// back on, exactly as an operator faces a LocalSystem service.
    #[test]
    fn the_granted_mask_is_the_one_a_client_asks_for() {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;

        let sid = resolve_sid(&current_user()).expect("the current user must resolve");

        let name = format!(r"\\.\pipe\dicom-gateway-test-{}", std::process::id());
        let sd = PipeSecurity::from_sddl(&format!("D:P{}", observer_ace(&sid)))
            .expect("observer-only descriptor");

        // A tokio pipe registers with the reactor, so it needs a runtime in
        // context — but not a running one: an instance is connectable as soon
        // as it exists, without anyone accepting on it.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let _guard = rt.enter();

        // SAFETY: `sd` outlives the call and owns a valid descriptor.
        let _server = unsafe {
            tokio::net::windows::named_pipe::ServerOptions::new()
                .first_pipe_instance(true)
                .create_with_security_attributes_raw(&name, sd.attributes_ptr())
        }
        .expect("cannot create the test pipe");

        OpenOptions::new()
            .read(true)
            .write(true)
            .access_mode(PIPE_CLIENT_ACCESS)
            .open(&name)
            .expect("the mask the ACE grants must open the pipe");

        // And the mask a plain read+write open would ask for must not, which is
        // why the client sets one explicitly.
        let wide = OpenOptions::new().read(true).write(true).open(&name);
        assert_eq!(
            wide.expect_err("GENERIC_WRITE asks for more than the ACE grants")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
}
