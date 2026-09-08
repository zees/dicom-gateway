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
//! Start the tray at login.
//!
//! Always a per-user, unprivileged entry — the `Run` key under
//! `HKEY_CURRENT_USER` on Windows, an XDG autostart desktop file on Linux.
//! Never a machine-wide one: the tray is a desktop application acting for
//! whoever is logged in, and arranging its own startup must not need elevation.
//!
//! Entries are keyed by deployment folder.  The tray is folder-scoped — see the
//! single-instance lock in [`super`] — so two folders each get their own entry
//! instead of one silently overwriting the other's.

use std::path::{Path, PathBuf};

/// Whether this platform has a login-entry mechanism implemented here.  macOS
/// wants a LaunchAgent plist, which nothing in this project has ever run, so
/// the checkbox is hidden there rather than ticking with no effect.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

/// Is the tray registered to start at login for this folder?
pub fn is_enabled(folder: &Path) -> bool {
    imp::exists(&key_for(folder))
}

/// Add or remove the login entry.
///
/// Adding overwrites whatever was there, so a deployment that moved corrects
/// itself the next time it is switched on.
pub fn set(folder: &Path, enabled: bool) -> Result<(), String> {
    let key = key_for(folder);
    if !enabled {
        return imp::clear(&key);
    }

    let exe = std::env::current_exe().map_err(|e| format!("cannot locate this executable: {e}"))?;
    imp::write(&key, &exe, &absolute(folder))
}

/// Login runs from a different working directory than the one the tray was
/// started in, so every path recorded in an entry has to be absolute.
fn absolute(folder: &Path) -> PathBuf {
    std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf())
}

/// A stable, registry- and filename-safe key for one deployment folder.
fn key_for(folder: &Path) -> String {
    let folder = absolute(folder);
    let full = folder.display().to_string();
    // Windows paths are case-insensitive, so the same folder typed two ways has
    // to land on one key; unix paths are not, and must not be merged.
    let full = if cfg!(windows) { full.to_lowercase() } else { full };

    // FNV-1a, spelled out rather than taken from `DefaultHasher`: this names a
    // registry entry that still has to match after a Rust upgrade, and the
    // standard hasher promises nothing across releases.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in full.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    // The leaf name is decoration — it makes the entry recognisable in Task
    // Manager's Startup tab.  The hash is what actually keeps folders apart.
    let leaf: String = folder
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let leaf = leaf.trim_matches('-');
    let leaf = if leaf.is_empty() { "folder" } else { leaf };

    format!("{leaf}-{:08x}", hash as u32)
}

#[cfg(windows)]
mod imp {
    use std::path::Path;

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegQueryValueExW, RegSetValueExW, HKEY,
            HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        },
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    /// Spelled out in full because this is what the operator reads in Task
    /// Manager's Startup tab when wondering what it is.
    fn value_name(key: &str) -> String {
        format!("DICOM Gateway Tray ({key})")
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Closes the key on every path out, including the error ones.
    struct Key(HKEY);

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful RegCreateKeyExW and is
            // closed exactly once, here.
            unsafe { RegCloseKey(self.0) };
        }
    }

    fn open(access: u32) -> Result<Key, String> {
        let path = wide(RUN_KEY);
        let mut key: HKEY = std::ptr::null_mut();

        // SAFETY: `path` is a NUL-terminated buffer that outlives the call and
        // `key` is a valid out-pointer.  Create rather than open so a profile
        // that somehow lacks the Run key still works; it is never volatile.
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                path.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                access,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("cannot open HKCU\\{RUN_KEY}: error {rc}"));
        }
        Ok(Key(key))
    }

    pub fn exists(key: &str) -> bool {
        let Ok(handle) = open(KEY_QUERY_VALUE) else {
            return false;
        };
        let name = wide(&value_name(key));
        let mut size: u32 = 0;

        // SAFETY: a null data pointer asks for the size alone, which is the
        // documented way to test a value's presence; `name` outlives the call.
        let rc = unsafe {
            RegQueryValueExW(
                handle.0,
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        rc == ERROR_SUCCESS
    }

    pub fn write(key: &str, exe: &Path, folder: &Path) -> Result<(), String> {
        // Both quoted: a deployment under "C:\Program Files\…" is ordinary, and
        // an unquoted Run entry would be split into several arguments.
        let command = format!("\"{}\" \"{}\"", exe.display(), folder.display());
        let data = wide(&command);
        let name = wide(&value_name(key));
        let handle = open(KEY_SET_VALUE)?;

        // SAFETY: `data` is a NUL-terminated UTF-16 buffer and the byte count
        // includes its terminator, as REG_SZ requires.  Both buffers outlive
        // the call.
        let rc = unsafe {
            RegSetValueExW(
                handle.0,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast::<u8>(),
                (std::mem::size_of_val(data.as_slice())) as u32,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(format!("cannot write the login entry: error {rc}"));
        }
        Ok(())
    }

    pub fn clear(key: &str) -> Result<(), String> {
        let handle = open(KEY_SET_VALUE)?;
        let name = wide(&value_name(key));

        // SAFETY: `name` is a NUL-terminated buffer that outlives the call.
        let rc = unsafe { RegDeleteValueW(handle.0, name.as_ptr()) };
        // Already absent is the state that was asked for.
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("cannot remove the login entry: error {rc}"));
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::{Path, PathBuf};

    fn desktop_file(key: &str) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;

        Some(
            base.join("autostart")
                .join(format!("dicom-gateway-tray-{key}.desktop")),
        )
    }

    /// Quote a path for a desktop-entry `Exec` line, which is neither a shell
    /// nor a plain string: the spec reserves backslash, quote, backtick and
    /// dollar inside a quoted argument.
    fn quote(path: &Path) -> String {
        let escaped = path
            .display()
            .to_string()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('`', "\\`")
            .replace('$', "\\$");
        format!("\"{escaped}\"")
    }

    pub fn exists(key: &str) -> bool {
        desktop_file(key).is_some_and(|p| p.is_file())
    }

    pub fn write(key: &str, exe: &Path, folder: &Path) -> Result<(), String> {
        let path =
            desktop_file(key).ok_or_else(|| "cannot locate the user's config directory".to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }

        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=DICOM Gateway tray\n\
             Comment=Manage the DICOM Gateway instances in {}\n\
             Exec={} {}\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n",
            folder.display(),
            quote(exe),
            quote(folder),
        );

        std::fs::write(&path, entry).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    pub fn clear(key: &str) -> Result<(), String> {
        let Some(path) = desktop_file(key) else {
            return Ok(());
        };

        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Already absent is the state that was asked for.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use std::path::Path;

    pub fn exists(_key: &str) -> bool {
        false
    }

    pub fn write(_key: &str, _exe: &Path, _folder: &Path) -> Result<(), String> {
        Err("starting at login is not implemented on this platform".to_string())
    }

    pub fn clear(_key: &str) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_folders_get_two_keys() {
        let a = key_for(Path::new("/srv/site-a"));
        let b = key_for(Path::new("/srv/site-b"));
        assert_ne!(a, b);
    }

    #[test]
    fn folders_sharing_a_leaf_name_still_differ() {
        // The decorative half of the key is identical here; only the hash of
        // the full path keeps the two deployments apart.
        let a = key_for(Path::new("/srv/one/gateway"));
        let b = key_for(Path::new("/srv/two/gateway"));
        assert!(a.starts_with("gateway-"));
        assert!(b.starts_with("gateway-"));
        assert_ne!(a, b);
    }

    #[test]
    fn the_key_is_safe_in_a_registry_name_and_a_file_name() {
        let key = key_for(Path::new("/srv/My Deployment (v2)!"));
        assert!(
            key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "unexpected characters in {key}"
        );
    }

    #[test]
    fn the_same_folder_always_produces_the_same_key() {
        assert_eq!(key_for(Path::new("/srv/site-a")), key_for(Path::new("/srv/site-a")));
    }

    /// Ignored by default because it touches the real per-user login entries.
    /// Run it by hand — `cargo test -- --ignored` — when the platform code
    /// changes; there is no other way to find out whether the registry calls
    /// and the desktop file are actually right.
    #[test]
    #[ignore = "writes to the real HKCU Run key / XDG autostart directory"]
    fn a_login_entry_round_trips() {
        if !SUPPORTED {
            return;
        }

        let folder = std::env::temp_dir().join("dicom-gateway-autostart-selftest");
        let key = key_for(&folder);
        assert!(!imp::exists(&key), "left over from an earlier run: {key}");

        let exe = std::env::current_exe().expect("cannot locate the test binary");
        imp::write(&key, &exe, &folder).expect("cannot write the entry");
        let present = imp::exists(&key);

        // Clean up *before* asserting: a failed assertion must not leave a
        // login entry behind that points at this test binary.
        imp::clear(&key).expect("cannot remove the entry");
        let gone = !imp::exists(&key);

        assert!(present, "the entry was written but could not be found");
        assert!(gone, "the entry survived removal");
    }
}
