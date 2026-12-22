// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS version and bundle identity lookups.


/// Read the running process's `CFBundleIdentifier` via CoreFoundation.
/// Returns `None` when the process has no associated bundle (e.g.
/// running the bare binary outside `CuaDriver.app`).
pub(crate) fn current_bundle_identifier() -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::bundle::{CFBundle, CFBundleGetMainBundle};

    unsafe {
        let raw = CFBundleGetMainBundle();
        if raw.is_null() {
            return None;
        }
        // CFBundleGetMainBundle returns a borrowed reference; wrap it
        // without retaining and read the bundle identifier. `bundle`
        // intentionally doesn't drop the underlying CF object.
        let bundle = CFBundle::wrap_under_get_rule(raw);
        bundle_identifier(&bundle)
    }
}

/// The macOS product version — e.g. "14.5". Used in the
/// `platform_supported` message; failure falls back to "unknown".
///
/// Read in-process from the `kern.osproductversion` sysctl. The previous
/// implementation spawned `/usr/bin/sw_vers` — a full fork/exec (several
/// ms) on every health_report call — to read the same value.
pub(crate) fn sw_vers_product_version() -> Option<String> {
    let name = std::ffi::CString::new("kern.osproductversion").ok()?;
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: name is a valid NUL-terminated C string, buf/len describe a
    // real writable buffer, and sysctlbyname writes at most `len` bytes.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len == 0 {
        return None;
    }
    // `len` includes the trailing NUL when present.
    let bytes = &buf[..len];
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    let v = std::str::from_utf8(&bytes[..end]).ok()?.trim().to_owned();
    if v.is_empty() {
        None
    } else {
        Some(v)
    }
}

pub(super) fn application_bundle_identifier_for_pid(pid: u32) -> Option<String> {
    use core_foundation::url::kCFURLPOSIXPathStyle;
    use security_framework::os::macos::code_signing::{Flags, GuestAttributes, SecCode};

    let mut attributes = GuestAttributes::new();
    attributes.set_pid(pid as libc::pid_t);
    let code = SecCode::copy_guest_with_attribues(None, &attributes, Flags::NONE).ok()?;
    let url = code.path(Flags::NONE).ok()?;
    let path = std::path::PathBuf::from(url.get_file_system_path(kCFURLPOSIXPathStyle).to_string());
    let bundle_path = path
        .ancestors()
        .find(|candidate| candidate.extension().is_some_and(|ext| ext == "app"))?;
    let bundle_url = core_foundation::url::CFURL::from_path(bundle_path, true)?;
    let bundle = core_foundation::bundle::CFBundle::new(bundle_url)?;
    bundle_identifier(&bundle)
}

fn bundle_identifier(bundle: &core_foundation::bundle::CFBundle) -> Option<String> {
    use core_foundation::base::TCFType;
    use core_foundation::string::CFString;

    unsafe {
        let id_ref = core_foundation::bundle::CFBundleGetIdentifier(bundle.as_concrete_TypeRef());
        if id_ref.is_null() {
            return None;
        }
        let id = CFString::wrap_under_get_rule(id_ref).to_string();
        (!id.is_empty()).then_some(id)
    }
}
