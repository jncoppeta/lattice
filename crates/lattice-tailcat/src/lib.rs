//! Native embedded Tailcat WireGuard/DERP transport for Lattice.
//!
//! Statically linked directly into the `lattice` binary via `liblattice_tailcat.a` —
//! zero external `tailcat` executable, zero runtime `.so` files, zero Tailscale account needed.
//!
//! ## Post-Quantum Security Invariants (`Noise_IKpsk2`)
//! WireGuard achieves post-quantum resistance against Harvest-Now-Decrypt-Later (HNDL)
//! attacks by mixing a 256-bit Preshared Key (`PSK`) into the `Noise_IKpsk2` handshake
//! chaining key alongside Curve25519 ECDH. This crate enforces hard PQC invariants at
//! the Rust boundary:
//! - Every Tailcat keypair generated, derived, or loaded MUST carry a non-zero,
//!   high-entropy 256-bit `preshared_key` distinct from the WireGuard `private_key`.
//! - All-zero (`psk:0000...0000`), short, malformed, repeated-byte, or low-entropy
//!   PSKs are rejected explicitly with a clear error.
//! - Existing key JSON files lacking `preshared_key` or containing an empty/all-zero
//!   PSK fail closed rather than silently running without PQ PSK protection.
//! - Outbound `ping` and `forward` tunnels reject any `tc...` address without a
//!   non-zero PSK.
//! - Temporary secret buffers (`seed`, `private_key`, `preshared_key`, raw key JSON,
//!   and `tc...` dial addresses) are zeroized with a compiler fence before drop.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};

/// Canonical outer-tunnel WireGuard + post-quantum PSK cipher suite identifier.
pub const TAILCAT_PQC_CIPHER: &str = "ChaCha20-Poly1305-256+Noise_IKpsk2";

const TAILCAT_NO_PSK_CIPHER: &str = "ChaCha20-Poly1305-256+Noise_IK(no-psk)";
const KEY_HEX_LEN: usize = 64;
const MIN_PSK_DISTINCT_BYTES: usize = 8;

unsafe extern "C" {
    fn lattice_tc_free(ptr: *mut c_void);
    fn lattice_tc_version(out: *mut *mut c_char) -> i32;
    fn lattice_tc_genkey(
        key_path: *const c_char,
        force: i32,
        out: *mut *mut c_char,
        err: *mut *mut c_char,
    ) -> i32;
    fn lattice_tc_setkey(
        key_path: *const c_char,
        seed: *const c_char,
        private_key: *const c_char,
        preshared_key: *const c_char,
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

/// Scrub sensitive key material in place and prevent dead-store elimination.
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        *b = 0;
    }
    std::hint::black_box(buf);
    compiler_fence(Ordering::SeqCst);
}

struct ZeroizingString(Option<String>);

impl ZeroizingString {
    fn new(s: String) -> Self {
        Self(Some(s))
    }

    fn as_str(&self) -> &str {
        self.0.as_deref().unwrap_or("")
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            let mut bytes = s.into_bytes();
            zeroize_bytes(&mut bytes);
        }
    }
}

struct ZeroizingCString(Option<CString>);

impl ZeroizingCString {
    fn new(raw: &str, label: &str) -> Result<Self, String> {
        let cs = CString::new(raw).map_err(|_| format!("invalid {label}"))?;
        Ok(Self(Some(cs)))
    }

    fn as_ptr(&self) -> *const c_char {
        self.0.as_ref().map_or(std::ptr::null(), |cs| cs.as_ptr())
    }
}

impl Drop for ZeroizingCString {
    fn drop(&mut self) {
        if let Some(cs) = self.0.take() {
            let mut bytes = cs.into_bytes_with_nul();
            zeroize_bytes(&mut bytes);
        }
    }
}

struct ZeroizingKey32([u8; 32]);

impl Drop for ZeroizingKey32 {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

fn constant_time_eq_slice(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn is_all_zero_32(bytes: &[u8; 32]) -> bool {
    let mut acc = 0u8;
    for &b in bytes {
        acc |= b;
    }
    std::hint::black_box(acc) == 0
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_hex_32(hex: &str, label: &str) -> Result<ZeroizingKey32, String> {
    if hex.len() != KEY_HEX_LEN {
        return Err(format!(
            "Tailcat {label} must be exactly 256 bits ({KEY_HEX_LEN} hex chars); got {} chars",
            hex.len()
        ));
    }
    let raw = hex.as_bytes();
    let mut out = ZeroizingKey32([0u8; 32]);
    for i in 0..32 {
        let hi = hex_nibble(raw[i * 2])
            .ok_or_else(|| format!("Tailcat {label} contains invalid hex characters"))?;
        let lo = hex_nibble(raw[i * 2 + 1])
            .ok_or_else(|| format!("Tailcat {label} contains invalid hex characters"))?;
        out.0[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn decode_and_validate_psk(raw: &str) -> Result<ZeroizingKey32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Tailcat preshared key (PSK) is empty; a non-zero 256-bit post-quantum PSK (psk:<64-hex>) is required"
                .to_string(),
        );
    }
    let hex_part = if let Some(rest) = trimmed.strip_prefix("psk:") {
        rest
    } else if trimmed.contains(':') {
        return Err(
            "invalid Tailcat preshared key prefix (expected psk:<64-hex> or 64-char hex)"
                .to_string(),
        );
    } else {
        trimmed
    };

    let key = decode_hex_32(hex_part, "preshared key")?;
    if is_all_zero_32(&key.0) {
        return Err(
            "Tailcat preshared key rejected: all-zero 256-bit PSK (0000...0000) is prohibited (disables Noise_IKpsk2 post-quantum HNDL protection)"
                .to_string(),
        );
    }
    if key.0.iter().all(|&b| b == key.0[0]) {
        return Err(
            "Tailcat preshared key rejected: weak degenerate repeated-byte PSK".to_string(),
        );
    }
    if constant_time_eq_slice(&key.0[..16], &key.0[16..]) {
        return Err(
            "Tailcat preshared key rejected: weak PSK with duplicated 128-bit halves".to_string(),
        );
    }
    let mut seen = [0u8; 256];
    let mut distinct = 0usize;
    for &b in &key.0 {
        let slot = &mut seen[usize::from(b)];
        if *slot == 0 {
            *slot = 1;
            distinct += 1;
        }
    }
    zeroize_bytes(&mut seen);
    if distinct < MIN_PSK_DISTINCT_BYTES {
        return Err(format!(
            "Tailcat preshared key rejected: weak low-entropy PSK ({distinct} distinct byte values; minimum {MIN_PSK_DISTINCT_BYTES} required)"
        ));
    }
    Ok(key)
}

fn decode_private_key_32(raw: &str) -> Result<ZeroizingKey32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Tailcat private key cannot be empty".to_string());
    }
    let hex_part = if let Some(rest) = trimmed.strip_prefix("privkey:") {
        rest
    } else if trimmed.contains(':') {
        return Err(
            "invalid Tailcat private key (expected privkey:<64-hex> or 64-char hex)".to_string(),
        );
    } else {
        trimmed
    };
    let key = decode_hex_32(hex_part, "private key")?;
    if is_all_zero_32(&key.0) {
        return Err("Tailcat private key rejected: all-zero private key is invalid".to_string());
    }
    Ok(key)
}

fn pqc_required_from(val: Option<&str>) -> bool {
    val.map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
    .unwrap_or(false)
}

/// Returns `true` when strict post-quantum enforcement (`LATTICE_PQC_REQUIRED=1`) is enabled.
pub fn pqc_required() -> bool {
    pqc_required_from(std::env::var("LATTICE_PQC_REQUIRED").ok().as_deref())
}

/// Validate a WireGuard/Tailcat 256-bit post-quantum preshared key (`psk:<64-hex>` or 64-char hex).
///
/// Explicitly rejects empty, short, malformed, all-zero (`0000...0000`), repeated-byte,
/// duplicated-half, and low-entropy PSKs. Decoded key bytes are zeroized before returning.
pub fn validate_preshared_key(raw: &str) -> Result<(), String> {
    let _validated = decode_and_validate_psk(raw)?;
    Ok(())
}

fn reject_if_symlink(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "refusing to use symlinked tailcat key file {}",
            path.display()
        ));
    }
    Ok(())
}

fn read_env_secret(name: &str) -> Option<ZeroizingString> {
    std::env::var(name)
        .ok()
        .map(ZeroizingString::new)
        .filter(|v| !v.as_str().trim().is_empty())
}

fn attach_pqc_metadata(val: &mut serde_json::Value, pqc_enabled: bool) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert("pqc_psk_enabled".to_string(), serde_json::Value::Bool(pqc_enabled));
        obj.insert(
            "cipher".to_string(),
            serde_json::Value::String(
                if pqc_enabled {
                    TAILCAT_PQC_CIPHER
                } else {
                    TAILCAT_NO_PSK_CIPHER
                }
                .to_string(),
            ),
        );
    }
}

fn read_existing_private_key_32(key_path: &Path) -> Option<ZeroizingKey32> {
    if key_path.as_os_str().is_empty() || !key_path.exists() {
        return None;
    }
    if reject_if_symlink(key_path).is_err() {
        return None;
    }
    let raw = ZeroizingString::new(std::fs::read_to_string(key_path).ok()?);
    let mut doc: serde_json::Value = serde_json::from_str(raw.as_str()).ok()?;
    let obj = doc.as_object_mut()?;
    let _psk_scrub = obj.remove("preshared_key").and_then(|v| match v {
        serde_json::Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });
    let priv_str = obj.remove("private_key").and_then(|v| match v {
        serde_json::Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    })?;
    decode_private_key_32(priv_str.as_str()).ok()
}

/// Validate an existing Tailcat key JSON file on disk and return safe public metadata
/// (never exposing `private_key` or `preshared_key`).
///
/// Fails closed on symlinks, malformed JSON, missing/empty/all-zero/weak PSKs, or a PSK
/// identical to the WireGuard private key.
pub fn validate_key_file(key_path: &Path) -> Result<serde_json::Value, String> {
    reject_if_symlink(key_path)?;
    let raw = ZeroizingString::new(
        std::fs::read_to_string(key_path)
            .map_err(|e| format!("read tailcat key file '{}': {e}", key_path.display()))?,
    );
    let mut doc: serde_json::Value = serde_json::from_str(raw.as_str())
        .map_err(|e| format!("parse tailcat key file '{}': {e}", key_path.display()))?;
    let obj = doc.as_object_mut().ok_or_else(|| {
        format!(
            "tailcat key file '{}' must contain a JSON object",
            key_path.display()
        )
    })?;

    // Move secret fields out of serde_json::Value into ZeroizingString so their exact
    // heap allocations are scrubbed on drop.
    let priv_str = obj.remove("private_key").and_then(|v| match v {
        serde_json::Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });
    let psk_str = obj.remove("preshared_key").and_then(|v| match v {
        serde_json::Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });
    let public_key = obj
        .get("public_key")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string();

    let priv_raw = priv_str.as_ref().ok_or_else(|| {
        format!(
            "Tailcat key file '{}' is missing `private_key`",
            key_path.display()
        )
    })?;
    let priv_bytes = decode_private_key_32(priv_raw.as_str()).map_err(|e| {
        format!(
            "Tailcat key file '{}' has invalid `private_key`: {e}",
            key_path.display()
        )
    })?;

    let psk_raw = match psk_str.as_ref() {
        Some(s) if !s.as_str().trim().is_empty() => s,
        _ => {
            return Err(format!(
                "Tailcat key file '{}' is missing a post-quantum preshared_key (Noise_IKpsk2 PSK); re-provision explicitly with `lattice tailcat setkey --preshared-key ...` or regenerate with `lattice tailcat genkey --force`",
                key_path.display()
            ));
        }
    };
    let psk_bytes = decode_and_validate_psk(psk_raw.as_str()).map_err(|e| {
        format!(
            "Tailcat key file '{}' failed post-quantum PSK validation: {e}. Re-provision with `lattice tailcat setkey --preshared-key ...` or `lattice tailcat genkey --force`",
            key_path.display()
        )
    })?;

    if constant_time_eq_slice(&priv_bytes.0, &psk_bytes.0) {
        return Err(format!(
            "Tailcat key file '{}' rejected: preshared_key must be independent of and distinct from private_key",
            key_path.display()
        ));
    }

    let mut meta = serde_json::json!({
        "key_path": key_path.display().to_string(),
        "public_key": public_key,
        "has_preshared_key": true,
    });
    attach_pqc_metadata(&mut meta, true);
    Ok(meta)
}

fn enforce_dial_address_pqc(addr: &str) -> Result<(), String> {
    let parsed = parse_address(addr)?;
    if parsed["has_preshared_key"].as_bool() != Some(true) {
        return Err(
            "Tailcat address rejected: missing non-zero 256-bit post-quantum preshared key (Noise_IKpsk2 required)"
                .to_string(),
        );
    }
    Ok(())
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
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            #[cfg(windows)]
            if let Ok(ad) = std::env::var("APPDATA")
                && !ad.trim().is_empty()
            {
                return PathBuf::from(ad.trim());
            }
            if let Ok(home) = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                && !home.trim().is_empty()
            {
                PathBuf::from(home).join(".config")
            } else {
                #[cfg(unix)]
                {
                    unsafe extern "C" {
                        fn geteuid() -> u32;
                    }
                    let uid = unsafe { geteuid() };
                    std::env::temp_dir().join(format!("lattice-config-{uid}"))
                }
                #[cfg(not(unix))]
                {
                    std::env::temp_dir().join("lattice-config")
                }
            }
        });
    let safe: String = clean
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(64)
        .collect();
    let final_name = if safe.is_empty() { "lattice" } else { safe.as_str() };
    base.join("lattice")
        .join("tailcat")
        .join(format!("{final_name}.json"))
}

pub fn version() -> String {
    let mut out: *mut c_char = std::ptr::null_mut();
    unsafe {
        lattice_tc_version(&mut out);
        take_c_string(out).unwrap_or_else(|| "tailcat-native/0.8.0".to_string())
    }
}

/// Resolve an effective Tailcat key file path from either an explicit `--key-file` path
/// (or `LATTICE_TAILCAT_KEY_FILE`) or a named key under `~/.config/lattice/tailcat/<name>.json`.
pub fn resolve_key_path(key_name: &str, key_file: Option<&Path>) -> PathBuf {
    if let Some(explicit) = key_file {
        return explicit.to_path_buf();
    }
    if let Ok(env_file) = std::env::var("LATTICE_TAILCAT_KEY_FILE") {
        let trimmed = env_file.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    key_file_path(key_name)
}

pub fn setkey(
    key_path: &Path,
    seed: Option<&str>,
    private_key: Option<&str>,
    preshared_key: Option<&str>,
) -> Result<serde_json::Value, String> {
    reject_if_symlink(key_path)?;

    if let Some(s) = seed
        && s.trim().is_empty()
    {
        return Err("Tailcat seed cannot be empty".to_string());
    }

    let env_seed = if seed.is_none() {
        read_env_secret("LATTICE_TAILCAT_SEED")
    } else {
        None
    };
    let env_priv = if private_key.is_none() {
        read_env_secret("LATTICE_TAILCAT_PRIVATE_KEY")
    } else {
        None
    };
    let env_psk = if preshared_key.is_none() {
        read_env_secret("LATTICE_TAILCAT_PSK")
    } else {
        None
    };

    let has_seed = seed.is_some() || env_seed.is_some();

    let priv_bytes = if let Some(pk) = private_key {
        Some(decode_private_key_32(pk)?)
    } else if let Some(ref epk) = env_priv {
        Some(decode_private_key_32(epk.as_str())?)
    } else {
        None
    };

    let psk_bytes = if let Some(psk) = preshared_key {
        Some(decode_and_validate_psk(psk)?)
    } else if let Some(ref epsk) = env_psk {
        Some(decode_and_validate_psk(epsk.as_str())?)
    } else {
        None
    };

    if let (Some(pk_b), Some(psk_b)) = (&priv_bytes, &psk_bytes)
        && constant_time_eq_slice(&pk_b.0, &psk_b.0)
    {
        return Err(
            "Tailcat preshared key rejected: PSK must be independent of and distinct from the WireGuard private key"
                .to_string(),
        );
    }

    // If only preshared_key is being updated on an existing key file, ensure it differs
    // from the existing private key before mutating disk state.
    if priv_bytes.is_none()
        && !has_seed
        && let Some(ref psk_b) = psk_bytes
        && let Some(existing_priv) = read_existing_private_key_32(key_path)
        && constant_time_eq_slice(&existing_priv.0, &psk_b.0)
    {
        return Err(
            "Tailcat preshared key rejected: PSK must be independent of and distinct from the WireGuard private key"
                .to_string(),
        );
    }

    if pqc_required() && priv_bytes.is_some() && psk_bytes.is_none() && !has_seed {
        return Err(
            "LATTICE_PQC_REQUIRED=1: explicit private_key requires an independent 256-bit preshared_key (or seed) so PSK cannot be recomputed from a quantum-recovered Curve25519 private key"
                .to_string(),
        );
    }

    if !has_seed && priv_bytes.is_none() && psk_bytes.is_none() && key_path.exists() {
        let _ = validate_key_file(key_path)?;
    }

    drop(priv_bytes);
    drop(psk_bytes);
    drop(env_seed);
    drop(env_priv);
    drop(env_psk);

    let kp = CString::new(key_path.to_string_lossy().as_bytes())
        .map_err(|_| "invalid key path".to_string())?;
    let c_seed = ZeroizingCString::new(seed.unwrap_or("").trim(), "seed")?;
    let c_priv = ZeroizingCString::new(private_key.unwrap_or("").trim(), "private key")?;
    let c_psk = ZeroizingCString::new(preshared_key.unwrap_or("").trim(), "preshared key")?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_setkey(
            kp.as_ptr(),
            c_seed.as_ptr(),
            c_priv.as_ptr(),
            c_psk.as_ptr(),
            &mut out,
            &mut err,
        )
    };
    drop(c_seed);
    drop(c_priv);
    drop(c_psk);

    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat setkey failed".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty setkey response".to_string())?;
    let mut val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse setkey json: {e}"))?;
    if val["has_preshared_key"].as_bool() != Some(true) {
        return Err(
            "tailcat setkey invariant violation: resulting keypair lacks a 256-bit preshared key"
                .to_string(),
        );
    }
    if !key_path.as_os_str().is_empty() {
        let _ = validate_key_file(key_path)?;
    }
    attach_pqc_metadata(&mut val, true);
    Ok(val)
}

pub fn genkey(key_path: &Path, force: bool) -> Result<serde_json::Value, String> {
    reject_if_symlink(key_path)?;
    if !force && !key_path.as_os_str().is_empty() && key_path.exists() {
        // Fail closed if an existing key file on disk lacks a valid non-zero 256-bit PSK
        // rather than letting the Go bridge silently substitute an unpersisted ephemeral PSK.
        let _ = validate_key_file(key_path)?;
    }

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
    let mut val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse genkey json: {e}"))?;
    if val["has_preshared_key"].as_bool() != Some(true) {
        return Err(
            "tailcat genkey invariant violation: generated keypair lacks a 256-bit preshared key"
                .to_string(),
        );
    }
    if !key_path.as_os_str().is_empty() {
        let _ = validate_key_file(key_path)?;
    }
    attach_pqc_metadata(&mut val, true);
    Ok(val)
}

pub fn parse_address(addr: &str) -> Result<serde_json::Value, String> {
    let c_addr = ZeroizingCString::new(addr.trim(), "address")?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { lattice_tc_parse(c_addr.as_ptr(), &mut out, &mut err) };
    drop(c_addr);

    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "invalid tailcat address".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty parse response".to_string())?;
    let mut val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse address json: {e}"))?;
    let has_psk = val["has_preshared_key"].as_bool().unwrap_or(false);
    attach_pqc_metadata(&mut val, has_psk);
    Ok(val)
}

pub fn ping(addr: &str, until_direct: bool, timeout_ms: i64) -> Result<serde_json::Value, String> {
    enforce_dial_address_pqc(addr)?;
    let c_addr = ZeroizingCString::new(addr.trim(), "address")?;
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
    drop(c_addr);

    let out_str = unsafe { take_c_string(out) };
    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat ping failed".to_string()));
    }
    let raw = out_str.ok_or_else(|| "empty ping response".to_string())?;
    let mut val: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| format!("parse ping json: {e}"))?;
    attach_pqc_metadata(&mut val, true);
    Ok(val)
}

/// Start the embedded Tailcat server synchronously (blocks until SIGINT/SIGTERM),
/// printing `{"listenAddr":"tc...","ports":[...]}` to stdout once bound.
pub fn serve(key_path: &Path, regenerate: bool, ports_csv: &str) -> Result<(), String> {
    let effective_path = if key_path.as_os_str().is_empty() {
        std::env::var("LATTICE_TAILCAT_KEY_FILE")
            .ok()
            .map(|v| PathBuf::from(v.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_default()
    } else {
        key_path.to_path_buf()
    };
    reject_if_symlink(&effective_path)?;

    let env_seed = read_env_secret("LATTICE_TAILCAT_SEED");
    let env_priv = read_env_secret("LATTICE_TAILCAT_PRIVATE_KEY");
    let env_psk = read_env_secret("LATTICE_TAILCAT_PSK");

    let env_priv_bytes = match env_priv.as_ref() {
        Some(epk) => Some(decode_private_key_32(epk.as_str())?),
        None => None,
    };
    let env_psk_bytes = match env_psk.as_ref() {
        Some(epsk) => Some(decode_and_validate_psk(epsk.as_str())?),
        None => None,
    };
    if let (Some(pk_b), Some(psk_b)) = (&env_priv_bytes, &env_psk_bytes)
        && constant_time_eq_slice(&pk_b.0, &psk_b.0)
    {
        return Err(
            "Tailcat preshared key rejected: LATTICE_TAILCAT_PSK must be distinct from LATTICE_TAILCAT_PRIVATE_KEY"
                .to_string(),
        );
    }
    if pqc_required()
        && env_priv_bytes.is_some()
        && env_psk_bytes.is_none()
        && env_seed.is_none()
    {
        return Err(
            "LATTICE_PQC_REQUIRED=1: LATTICE_TAILCAT_PRIVATE_KEY requires an independent LATTICE_TAILCAT_PSK (or LATTICE_TAILCAT_SEED)"
                .to_string(),
        );
    }

    let has_env_override = env_seed.is_some() || env_priv.is_some() || env_psk.is_some();
    drop(env_priv_bytes);
    drop(env_psk_bytes);
    drop(env_seed);
    drop(env_priv);
    drop(env_psk);

    let mut effective_regen = regenerate;
    if !has_env_override && !effective_path.as_os_str().is_empty() {
        if !regenerate && effective_path.exists() {
            let _ = validate_key_file(&effective_path)?;
        } else {
            // Generate/regenerate and verify a non-zero 256-bit PSK on disk before serving.
            let _ = genkey(&effective_path, regenerate)?;
            effective_regen = false;
        }
    }

    let kp = CString::new(effective_path.to_string_lossy().as_bytes())
        .map_err(|_| "invalid key path".to_string())?;
    let ports = CString::new(ports_csv.trim()).map_err(|_| "invalid ports".to_string())?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_serve(
            kp.as_ptr(),
            i32::from(effective_regen),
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
    enforce_dial_address_pqc(addr)?;
    let c_addr = ZeroizingCString::new(addr.trim(), "address")?;
    let c_bind = CString::new(bind_addr.trim()).map_err(|_| "invalid bind addr".to_string())?;
    let c_specs = CString::new(specs_csv.trim()).map_err(|_| "invalid specs".to_string())?;
    let mut err: *mut c_char = std::ptr::null_mut();
    let rc = unsafe {
        lattice_tc_forward(c_addr.as_ptr(), c_bind.as_ptr(), c_specs.as_ptr(), &mut err)
    };
    drop(c_addr);

    let err_str = unsafe { take_c_string(err) };
    if rc != 0 {
        return Err(err_str.unwrap_or_else(|| "tailcat forward failed".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lattice-tc-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn native_tailcat_version_and_genkey_work_without_external_binary() {
        assert_eq!(version(), "tailcat-native/0.8.0");
        let dir = unique_test_dir("genkey");
        let key_path = dir.join("test-key.json");
        let generated = genkey(&key_path, true).expect("genkey succeeds");
        assert!(
            generated["public_key"]
                .as_str()
                .unwrap_or("")
                .starts_with("nodekey:")
        );
        assert_eq!(generated["has_preshared_key"], true);
        assert_eq!(generated["pqc_psk_enabled"], true);
        assert_eq!(generated["cipher"], TAILCAT_PQC_CIPHER);
        assert!(
            generated.get("preshared_key").is_none(),
            "genkey metadata JSON must not leak raw PSK"
        );
        assert!(
            generated.get("private_key").is_none(),
            "genkey metadata JSON must not leak raw private key"
        );

        // Second call without force preserves the exact same key
        let reloaded = genkey(&key_path, false).expect("reload succeeds");
        assert_eq!(reloaded["public_key"], generated["public_key"]);
        assert_eq!(reloaded["pqc_psk_enabled"], true);
        assert_eq!(reloaded["cipher"], TAILCAT_PQC_CIPHER);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deterministic_seed_and_explicit_private_key_work_without_random_generation() {
        let dir = unique_test_dir("det");
        let p1 = dir.join("seed-a.json");
        let p2 = dir.join("seed-b.json");
        let p3 = dir.join("seed-c.json");

        let r1 = setkey(&p1, Some("my-fixed-tunnel-secret"), None, None).expect("seed 1");
        let r2 = setkey(&p2, Some("my-fixed-tunnel-secret"), None, None).expect("seed 2");
        let r3 = setkey(&p3, Some("different-secret"), None, None).expect("seed 3");

        assert_eq!(
            r1["public_key"], r2["public_key"],
            "same seed -> identical public key"
        );
        assert_eq!(r1["source"], "seed");
        assert_eq!(r1["pqc_psk_enabled"], true);
        assert_eq!(r1["cipher"], TAILCAT_PQC_CIPHER);
        assert_ne!(
            r1["public_key"], r3["public_key"],
            "different seed -> different key"
        );
        assert_eq!(
            std::fs::read_to_string(&p1).unwrap(),
            std::fs::read_to_string(&p2).unwrap(),
            "same seed -> byte-identical persisted key file"
        );

        let raw_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p1).unwrap()).unwrap();
        let priv_txt = raw_json["private_key"].as_str().unwrap();
        let psk_txt = raw_json["preshared_key"].as_str().unwrap();
        let p4 = dir.join("explicit.json");
        let r4 = setkey(&p4, None, Some(priv_txt), Some(psk_txt)).expect("explicit keys");
        assert_eq!(r4["public_key"], r1["public_key"]);
        assert_eq!(r4["source"], "explicit");
        assert_eq!(r4["pqc_psk_enabled"], true);
        assert_eq!(r4["cipher"], TAILCAT_PQC_CIPHER);

        let bad = setkey(&dir.join("bad.json"), None, Some("not-a-valid-key"), None);
        assert!(bad.is_err(), "malformed private key must fail loudly");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_zero_and_weak_preshared_keys_are_explicitly_rejected() {
        let dir = unique_test_dir("reject-psk");
        let base_path = dir.join("base.json");
        let _ = genkey(&base_path, true).expect("seed base key");
        let raw_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
        let priv_txt = raw_json["private_key"].as_str().unwrap();

        let all_zero_prefixed = format!("psk:{}", "0".repeat(64));
        let all_zero_bare = "0".repeat(64);
        let repeated_byte = format!("psk:{}", "aa".repeat(32));
        let low_entropy_pattern = format!("psk:{}", "01020304".repeat(8));
        let dup_halves = format!("psk:{}", "0123456789abcdef1032547698badcfe".repeat(2));
        let short_psk = "psk:0123456789abcdef";
        let non_hex = format!("psk:{}", "z".repeat(64));

        // Direct validation rejects all-zero and weak PSKs with clear messages.
        let err_zero = validate_preshared_key(&all_zero_prefixed)
            .expect_err("all-zero prefixed PSK must be rejected");
        assert!(
            err_zero.contains("all-zero"),
            "error should explain all-zero rejection, got: {err_zero}"
        );
        assert!(validate_preshared_key(&all_zero_bare).is_err());
        assert!(validate_preshared_key("").is_err());
        assert!(validate_preshared_key("   ").is_err());
        assert!(validate_preshared_key(&repeated_byte).is_err());
        assert!(validate_preshared_key(&low_entropy_pattern).is_err());
        assert!(validate_preshared_key(&dup_halves).is_err());
        assert!(validate_preshared_key(short_psk).is_err());
        assert!(validate_preshared_key(&non_hex).is_err());

        // setkey rejects all-zero and weak PSKs before touching disk.
        let target = dir.join("rejected.json");
        let err_setkey_zero = setkey(&target, None, Some(priv_txt), Some(&all_zero_prefixed))
            .expect_err("setkey must reject all-zero PSK");
        assert!(err_setkey_zero.contains("all-zero"));
        assert!(!target.exists(), "rejected setkey must not write key file");

        assert!(setkey(&target, None, Some(priv_txt), Some(&all_zero_bare)).is_err());
        assert!(setkey(&target, None, Some(priv_txt), Some("")).is_err());
        assert!(setkey(&target, None, Some(priv_txt), Some(short_psk)).is_err());
        assert!(setkey(&target, None, Some(priv_txt), Some(&repeated_byte)).is_err());
        assert!(setkey(&target, None, Some(priv_txt), Some(&low_entropy_pattern)).is_err());
        assert!(setkey(&target, None, Some(priv_txt), Some(&dup_halves)).is_err());

        // PSK equal to the WireGuard private key must be rejected.
        let priv_hex = priv_txt.strip_prefix("privkey:").unwrap();
        let same_as_priv = format!("psk:{priv_hex}");
        let err_same = setkey(&target, None, Some(priv_txt), Some(&same_as_priv))
            .expect_err("PSK equal to private_key must be rejected");
        assert!(
            err_same.contains("distinct"),
            "expected distinctness error, got: {err_same}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_and_seed_derived_keys_always_have_nonzero_distinct_256bit_psk() {
        let dir = unique_test_dir("pqc-invariants");

        // 1. Randomly generated keys via genkey
        let p_gen1 = dir.join("gen1.json");
        let p_gen2 = dir.join("gen2.json");
        let g1 = genkey(&p_gen1, true).expect("genkey 1");
        let g2 = genkey(&p_gen2, true).expect("genkey 2");
        assert_eq!(g1["pqc_psk_enabled"], true);
        assert_eq!(g1["cipher"], TAILCAT_PQC_CIPHER);

        let doc1: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p_gen1).unwrap()).unwrap();
        let doc2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p_gen2).unwrap()).unwrap();

        let psk1 = doc1["preshared_key"].as_str().expect("gen1 psk");
        let psk2 = doc2["preshared_key"].as_str().expect("gen2 psk");
        let priv1 = doc1["private_key"].as_str().expect("gen1 priv");

        assert!(psk1.starts_with("psk:"), "PSK must carry psk: prefix");
        assert_eq!(psk1.len(), 4 + 64, "PSK must be psk: + 64 hex chars");
        assert!(
            psk1[4..].bytes().all(|b| b.is_ascii_hexdigit()),
            "PSK payload must be valid hex"
        );
        validate_preshared_key(psk1).expect("generated PSK must pass entropy/non-zero checks");
        assert_ne!(
            psk1.strip_prefix("psk:").unwrap(),
            priv1.strip_prefix("privkey:").unwrap(),
            "generated PSK must be distinct from private key"
        );
        assert_ne!(psk1, psk2, "independent genkey runs must generate distinct PSKs");
        assert_eq!(g2["pqc_psk_enabled"], true);

        // 2. Seed-derived deterministic keys via setkey
        let p_seed1 = dir.join("seed1.json");
        let p_seed2 = dir.join("seed2.json");
        let s1 = setkey(&p_seed1, Some("quantum-safe-seed-alpha"), None, None).expect("seed 1");
        let s2 = setkey(&p_seed2, Some("quantum-safe-seed-beta"), None, None).expect("seed 2");
        assert_eq!(s1["pqc_psk_enabled"], true);
        assert_eq!(s1["cipher"], TAILCAT_PQC_CIPHER);
        assert_eq!(s2["pqc_psk_enabled"], true);

        let sdoc1: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p_seed1).unwrap()).unwrap();
        let sdoc2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&p_seed2).unwrap()).unwrap();
        let spsk1 = sdoc1["preshared_key"].as_str().expect("seed1 psk");
        let spsk2 = sdoc2["preshared_key"].as_str().expect("seed2 psk");
        let spriv1 = sdoc1["private_key"].as_str().expect("seed1 priv");

        assert!(spsk1.starts_with("psk:"));
        assert_eq!(spsk1.len(), 4 + 64);
        validate_preshared_key(spsk1).expect("seed-derived PSK must pass validation");
        assert_ne!(
            spsk1.strip_prefix("psk:").unwrap(),
            spriv1.strip_prefix("privkey:").unwrap(),
            "seed-derived PSK must be distinct from seed-derived private key"
        );
        assert_ne!(spsk1, spsk2, "different seeds must yield different PSKs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_key_file_missing_or_zero_psk_fails_closed_until_reprovisioned() {
        let dir = unique_test_dir("legacy-key");
        let valid_path = dir.join("valid.json");
        let _ = genkey(&valid_path, true).expect("create valid key");
        let valid_doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&valid_path).unwrap()).unwrap();
        let priv_txt = valid_doc["private_key"].as_str().unwrap();
        let pub_txt = valid_doc["public_key"].as_str().unwrap();
        let valid_psk = valid_doc["preshared_key"].as_str().unwrap();

        // Case 1: Key JSON lacking preshared_key entirely
        let missing_psk_path = dir.join("missing-psk.json");
        std::fs::write(
            &missing_psk_path,
            serde_json::json!({
                "private_key": priv_txt,
                "public_key": pub_txt,
            })
            .to_string(),
        )
        .unwrap();
        let err_missing = genkey(&missing_psk_path, false)
            .expect_err("genkey without force must reject key file lacking preshared_key");
        assert!(err_missing.contains("preshared_key"));
        assert!(validate_key_file(&missing_psk_path).is_err());
        assert!(serve(&missing_psk_path, false, "3478").is_err());

        // Case 2: Key JSON with all-zero preshared_key
        let zero_psk_path = dir.join("zero-psk.json");
        std::fs::write(
            &zero_psk_path,
            serde_json::json!({
                "private_key": priv_txt,
                "public_key": pub_txt,
                "preshared_key": format!("psk:{}", "0".repeat(64)),
            })
            .to_string(),
        )
        .unwrap();
        let err_zero = validate_key_file(&zero_psk_path)
            .expect_err("validate_key_file must reject all-zero PSK");
        assert!(err_zero.contains("all-zero"));
        assert!(genkey(&zero_psk_path, false).is_err());
        assert!(serve(&zero_psk_path, false, "3478").is_err());

        // Case 3: Explicit PSK provisioning repairs the file and restores valid PQC metadata
        let repaired = setkey(&missing_psk_path, None, None, Some(valid_psk))
            .expect("explicit PSK provisioning repairs missing-PSK key file");
        assert_eq!(repaired["pqc_psk_enabled"], true);
        assert_eq!(repaired["cipher"], TAILCAT_PQC_CIPHER);

        let meta = validate_key_file(&missing_psk_path).expect("repaired file passes validation");
        assert_eq!(meta["pqc_psk_enabled"], true);
        assert_eq!(meta["cipher"], TAILCAT_PQC_CIPHER);
        assert!(meta.get("preshared_key").is_none());
        assert!(meta.get("private_key").is_none());

        // Case 4: Force-regenerating a broken file creates a fresh valid PQC keypair
        let regen = genkey(&zero_psk_path, true).expect("genkey --force replaces broken key file");
        assert_eq!(regen["pqc_psk_enabled"], true);
        assert_eq!(regen["cipher"], TAILCAT_PQC_CIPHER);
        assert!(validate_key_file(&zero_psk_path).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zeroization_and_pqc_env_parser_and_symlink_rejection_work() {
        let mut secret = [0xA5u8; 32];
        zeroize_bytes(&mut secret);
        assert_eq!(secret, [0u8; 32]);

        assert!(pqc_required_from(Some("1")));
        assert!(pqc_required_from(Some("true")));
        assert!(pqc_required_from(Some("TRUE")));
        assert!(pqc_required_from(Some("yes")));
        assert!(pqc_required_from(Some("on")));
        assert!(!pqc_required_from(None));
        assert!(!pqc_required_from(Some("")));
        assert!(!pqc_required_from(Some("0")));
        assert!(!pqc_required_from(Some("false")));

        #[cfg(unix)]
        {
            let dir = unique_test_dir("symlink");
            let real = dir.join("real.json");
            let link = dir.join("link.json");
            let _ = genkey(&real, true).expect("real key");
            std::os::unix::fs::symlink(&real, &link).expect("create symlink");
            assert!(validate_key_file(&link).is_err());
            assert!(genkey(&link, false).is_err());
            assert!(genkey(&link, true).is_err());
            assert!(setkey(&link, Some("seed"), None, None).is_err());
            assert!(serve(&link, false, "3478").is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
