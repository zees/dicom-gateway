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
use std::ptr;
use windows_sys::Win32::{
    Foundation::{LocalFree, HLOCAL},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
};

/// `D:P` — a protected DACL, so no inherited ACE can widen it — granting full
/// access to LocalSystem (`SY`), the Administrators group (`BA`) and the
/// object's owner (`OW`), and nothing to anyone else.
///
/// A gateway installed as a service runs as LocalSystem and is observed by an
/// elevated tray; a gateway run interactively is owned by the user who started
/// it.  Both cases are covered without enumerating SIDs at runtime.
const SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";

pub struct PipeSecurity {
    descriptor: PSECURITY_DESCRIPTOR,
    attributes: SECURITY_ATTRIBUTES,
}

// The descriptor is a plain allocation that is only read by the OS while
// creating a pipe instance; it is freed exactly once, in `Drop`.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    pub fn new() -> Result<Self> {
        let sddl: Vec<u16> = SDDL.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();

        // SAFETY: `sddl` is a NUL-terminated UTF-16 buffer that outlives the
        // call, and `descriptor` is a valid out-pointer.  On success the callee
        // allocates with LocalAlloc, which `Drop` releases.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        if ok == 0 || descriptor.is_null() {
            return Err(anyhow!(
                "cannot build the observe pipe security descriptor: {}",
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
