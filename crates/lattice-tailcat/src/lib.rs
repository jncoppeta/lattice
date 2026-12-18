//! Native embedded Tailcat WireGuard/DERP transport for Lattice.
//!
//! Statically linked directly into the `lattice` binary via `liblattice_tailcat.a` —
//! zero external `tailcat` executable, zero runtime `.so` files, zero Tailscale account needed.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};

unsafe extern "C" {
    fn lattice_tc_free(ptr: *mut c_void);
    fn lattice_tc_version(out: *mut *mut c_char) -> i32;
    fn lattice_tc_genkey(
        key_path: *const c_char,
        force: i32,
        out: *mut *mut c_char,
        err: *mut *mut c_char,
    ) -> i32;
    fn lattice_tc_parse(
        addr: *const c_char,
        out: *mut *mut c_char,
        err: *mut *mut c_char,
    ) -> i32;
    fn lattice_tc_ping(
        addr: *const c_char,
        until_direct: i32,
        timeout_ms: i64,
        out: *mut *mut c_char,
        err: *mut *mut c_char,
    ) -> i32;
    fn lattice_tc_serve(
        key_path: *const c_char,
        regenerate: i32,
        ports_csv: *const c_char,
        err: *mut *mut c_char,
    ) -> i32;
    fn lattice_tc_forward(
        addr: *const c_char,
        bind_addr: *const c_char,
        specs_csv: *const c_char,
        err: *mut *mut c_char,
    ) -> i32;
}

unsafe fn take_c_string(ptr: *mut c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
    unsafe { lattice_tc_free(ptr.cast()) };
    Some(s)
}

/// Default persistent key path for a named Lattice Tailcat identity:
/// `$XDG_CONFIG_HOME/lattice/tailcat/<name>.json` (or `~/.config/lattice/tailcat/<name>.json`).
pub fn key_file_path(key_name: &str) -> PathBuf {
    let clean = key_name.trim();
    if clean.contains('/') || clean.ends_with(".json") {
        return PathBuf::from(clean);
    }
    let base = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            PathBuf::from(home).join(".config")
        });
    let safe = if clean.is_empty() { "lattice" } else { clean };
    base.join("lattice")
        .join("tailcat")
        .join(format!("{safe}.json"))
}

pub fn version() -> String {
    let mut out: *mut c_char = std::ptr::null_mut();
    unsafe {
        lattice_tc_version(&mut out);
        take_c_string(out).unwrap_or_else(|| "tailcat-native/0.8.0".to_string())
    }
}

pub fn genkey(key_path: &Path, force: bool) -> Result<serde_json::Value, String> {
    let kp = CString::new(key_path.to_string_lossy().as_bytes())
        .map_err(|_| "invalid key path".to_string())?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { lattice_tc_genkey(kp.as_ptr(), i32::from(force), &mut out, &mut err) };
    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat genkey failed".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty genkey response".to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("parse genkey json: {e}"))
}

pub fn parse_address(addr: &str) -> Result<serde_json::Value, String> {
    let c_addr = CString::new(addr.trim()).map_err(|_| "invalid address".to_string())?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { lattice_tc_parse(c_addr.as_ptr(), &mut out, &mut err) };
    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "invalid tailcat address".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty parse response".to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("parse address json: {e}"))
}

pub fn ping(addr: &str, until_direct: bool, timeout_ms: i64) -> Result<serde_json::Value, String> {
    let c_addr = CString::new(addr.trim()).map_err(|_| "invalid address".to_string())?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_ping(
            c_addr.as_ptr(),
            i32::from(until_direct),
            timeout_ms,
            &mut out,
            &mut err,
        )
    };
    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat ping failed".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty ping response".to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("parse ping json: {e}"))
}

/// Start the embedded Tailcat server synchronously (blocks until SIGINT/SIGTERM),
/// printing `{"listenAddr":"tc...","ports":[...]}` to stdout once bound.
pub fn serve(key_path: &Path, regenerate: bool, ports_csv: &str) -> Result<(), String> {
    let kp = CString::new(key_path.to_string_lossy().as_bytes())
        .map_err(|_| "invalid key path".to_string())?;
    let ports = CString::new(ports_csv.trim()).map_err(|_| "invalid ports".to_string())?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_serve(
            kp.as_ptr(),
            i32::from(regenerate),
            ports.as_ptr(),
            &mut err,
        )
    };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat serve failed".to_string()));
    }
    Ok(())
}

/// Forward one or more `local:remote` TCP ports to a remote Tailcat address synchronously
/// (blocks until SIGINT/SIGTERM), printing `{"forwarding":[...]}` to stdout once bound.
pub fn forward(addr: &str, bind_addr: &str, specs_csv: &str) -> Result<(), String> {
    let c_addr = CString::new(addr.trim()).map_err(|_| "invalid address".to_string())?;
    let c_bind = CString::new(bind_addr.trim()).map_err(|_| "invalid bind addr".to_string())?;
    let c_specs = CString::new(specs_csv.trim()).map_err(|_| "invalid specs".to_string())?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_forward(c_addr.as_ptr(), c_bind.as_ptr(), c_specs.as_ptr(), &mut err)
    };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat forward failed".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_tailcat_version_and_genkey_work_without_external_binary() {
        assert_eq!(version(), "tailcat-native/0.8.0");
        let dir = std::env::temp_dir().join(format!("lattice-tc-test-{}", std::process::id()));
        let key_path = dir.join("test-key.json");
        let generated = genkey(&key_path, true).expect("genkey succeeds");
        assert!(generated["public_key"].as_str().unwrap_or("").starts_with("nodekey:"));
        assert_eq!(generated["has_preshared_key"], true);
        // Second call without force preserves the exact same key
        let reloaded = genkey(&key_path, false).expect("reload succeeds");
        assert_eq!(reloaded["public_key"], generated["public_key"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
