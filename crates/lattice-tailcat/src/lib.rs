//! 100% Pure-Rust Tailcat WireGuard (`Noise_IKpsk2`) + DERP v2 + `smoltcp` Userspace IPv6/TCP Transport.
//!
//! Zero Go, zero CGO, zero gVisor, zero external `tailcat` binary, zero root/admin privileges.
//! Runs under symmetric Linux (`Landlock` + deny-by-default `seccomp-bpf` allowlist + `RLIMIT_CORE=0`)
//! and macOS (`(deny default)` Seatbelt + `PT_DENY_ATTACH` + `RLIMIT_CORE=0`) OS isolation.
//!
//! ## Post-Quantum Security Invariants (`Noise_IKpsk2`)
//! - Every Tailcat keypair generated, derived, or loaded MUST carry a non-zero,
//!   high-entropy 256-bit `preshared_key` distinct from the WireGuard `private_key`.
//! - All-zero (`psk:0000...0000`), short, malformed, repeated-byte, or low-entropy
//!   PSKs are rejected explicitly with a clear error.
//! - Existing key JSON files lacking `preshared_key` or containing an empty/all-zero
//!   PSK fail closed rather than silently running without PQ PSK protection.
//! - Outbound `ping` and `forward` tunnels reject any `tc...` address without a
//!   non-zero PSK, any `InsecureForTests` MITM flag, or any blocked SSRF DERP address.
//! - Temporary secret buffers are zeroized with a compiler fence before drop.

pub mod cbor_wire;
pub mod derp;
pub mod disco;
pub mod nacl_box;
pub mod netstack;
pub mod peers;
pub mod wireguard;

pub use peers::{
    AuthorizedPeer, DEFAULT_MAX_ACTIVE_CONTROLLERS, DEFAULT_PAIR_WINDOW_SECS, DerpConfig, DerpMode,
    PeerAuthMode, PeerRegistry, PrivateDerpServer, client_key_file_path, derp_config_file_path,
    is_unconditionally_blocked_derp_ip, normalize_node_pubkey, normalize_sha256_fp,
    parse_duration_secs, peers_file_path, tailcat_config_dir,
};

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{Ordering, compiler_fence};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cbor_wire::{
    WireConnInfo, clamp_curve25519, derive_deterministic_keys, format_discokey, format_nodekey,
    format_privkey, format_psk, tc_addr_for_key, x25519_public,
};
use crate::derp::{
    DEFAULT_DERP_MAP_URL, fetch_public_derp_map, select_server_derp_region, validate_dial_addr,
};
use crate::netstack::{ClientHandle, PeerGateConfig, ServerConfig, start_server};

/// Canonical outer-tunnel WireGuard + post-quantum PSK cipher suite identifier.
pub const TAILCAT_PQC_CIPHER: &str = "ChaCha20-Poly1305-256+Noise_IKpsk2";

const TAILCAT_NO_PSK_CIPHER: &str = "ChaCha20-Poly1305-256+Noise_IK(no-psk)";
const KEY_HEX_LEN: usize = 64;
const MIN_PSK_DISTINCT_BYTES: usize = 8;
const DEFAULT_UDP_PORT: u16 = 3478;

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

struct ZeroizingKey32([u8; 32]);

impl Drop for ZeroizingKey32 {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

fn constant_time_eq_slice(a: &[u8], b: &[u8]) -> bool {
    lattice_core::constant_time_eq(a, b)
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

fn attach_pqc_metadata(val: &mut Value, pqc_enabled: bool) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert("pqc_psk_enabled".to_string(), Value::Bool(pqc_enabled));
        obj.insert(
            "cipher".to_string(),
            Value::String(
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedKeyFile {
    private_key: String,
    public_key: String,
    preshared_key: String,
}

fn write_persisted_key(path: &Path, priv_k: &[u8; 32], psk: &[u8; 32]) -> Result<String, String> {
    let pub_k = x25519_public(priv_k);
    let pub_str = format_nodekey(&pub_k);
    let doc = PersistedKeyFile {
        private_key: format_privkey(priv_k),
        public_key: pub_str.clone(),
        preshared_key: format_psk(psk),
    };
    if !path.as_os_str().is_empty() {
        reject_if_symlink(path)?;
        if let Some(parent) = path.parent() {
            lattice_core::platform::ensure_private_dir(parent)
                .map_err(|e| format!("create tailcat key dir: {e}"))?;
        }
        let mut bytes = serde_json::to_vec_pretty(&doc).map_err(|e| format!("serialize key: {e}"))?;
        bytes.push(b'\n');
        let res = lattice_core::platform::write_private_atomic(path, &bytes);
        zeroize_bytes(&mut bytes);
        res.map_err(|e| format!("write tailcat key file '{}': {e}", path.display()))?;
    }
    Ok(pub_str)
}

fn generate_random_keypair() -> (ZeroizingKey32, ZeroizingKey32) {
    let rng = SystemRandom::new();
    let mut priv_raw = [0u8; 32];
    rng.fill(&mut priv_raw).expect("CSPRNG");
    let priv_k = ZeroizingKey32(clamp_curve25519(priv_raw));
    zeroize_bytes(&mut priv_raw);

    let mut psk_raw = [0u8; 32];
    loop {
        rng.fill(&mut psk_raw).expect("CSPRNG");
        if !is_all_zero_32(&psk_raw) && !constant_time_eq_slice(&psk_raw, &priv_k.0) {
            break;
        }
    }
    (priv_k, ZeroizingKey32(psk_raw))
}

fn load_keypair_raw(key_path: &Path) -> Result<(ZeroizingKey32, ZeroizingKey32, String), String> {
    reject_if_symlink(key_path)?;
    let raw = ZeroizingString::new(
        std::fs::read_to_string(key_path)
            .map_err(|e| format!("read tailcat key file '{}': {e}", key_path.display()))?,
    );
    let mut doc: Value = serde_json::from_str(raw.as_str())
        .map_err(|e| format!("parse tailcat key file '{}': {e}", key_path.display()))?;
    let obj = doc.as_object_mut().ok_or_else(|| {
        format!(
            "tailcat key file '{}' must contain a JSON object",
            key_path.display()
        )
    })?;
    let priv_str = obj.remove("private_key").and_then(|v| match v {
        Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });
    let psk_str = obj.remove("preshared_key").and_then(|v| match v {
        Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });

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

    let pub_key = format_nodekey(&x25519_public(&priv_bytes.0));
    Ok((priv_bytes, psk_bytes, pub_key))
}

fn read_existing_private_key_32(key_path: &Path) -> Option<ZeroizingKey32> {
    if key_path.as_os_str().is_empty() || !key_path.exists() {
        return None;
    }
    if reject_if_symlink(key_path).is_err() {
        return None;
    }
    let raw = ZeroizingString::new(std::fs::read_to_string(key_path).ok()?);
    let mut doc: Value = serde_json::from_str(raw.as_str()).ok()?;
    let obj = doc.as_object_mut()?;
    let _psk_scrub = obj.remove("preshared_key").and_then(|v| match v {
        Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    });
    let priv_str = obj.remove("private_key").and_then(|v| match v {
        Value::String(s) => Some(ZeroizingString::new(s)),
        _ => None,
    })?;
    decode_private_key_32(priv_str.as_str()).ok()
}

/// Validate an existing Tailcat key JSON file on disk and return safe public metadata
/// (never exposing `private_key` or `preshared_key`).
pub fn validate_key_file(key_path: &Path) -> Result<Value, String> {
    let (_priv_k, _psk, public_key) = load_keypair_raw(key_path)?;
    let mut meta = json!({
        "key_path": key_path.display().to_string(),
        "public_key": public_key,
        "has_preshared_key": true,
    });
    attach_pqc_metadata(&mut meta, true);
    Ok(meta)
}

/// Default persistent key path for a named Lattice Tailcat identity:
/// `$XDG_CONFIG_HOME/lattice/tailcat/<name>.json` (or `~/.config/lattice/tailcat/<name>.json`).
pub fn key_file_path(key_name: &str) -> PathBuf {
    let clean = key_name.trim();
    let base = lattice_core::platform::config_dir();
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
    "tailcat-rust/1.0.0".to_string()
}

/// Derives a deterministic, domain-separated X25519 client keypair for a specific remote
/// Tailcat server and purpose (`"forward"` vs `"ping"`).
///
/// Prevents multi-node DERP eviction wars when one hub runs multiple concurrent `tailcat forward`
/// (and `tailcat ping`) processes through the same DERP region — every target server gets its own
/// distinct, stable `node_pub` so DERP never kicks sibling tunnels off, while `pair_once` and
/// `peers.json` allowlists still recognize the exact same controller key across reconnects.
fn derive_scoped_client_key(
    base_priv: &[u8; 32],
    server_pub: &[u8; 32],
    purpose: &str,
) -> ZeroizingKey32 {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"lattice-tailcat-scoped-client-v1\0");
    ctx.update(purpose.as_bytes());
    ctx.update(b"\0");
    ctx.update(base_priv);
    ctx.update(server_pub);
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest.as_ref()[..32]);
    // Standard RFC 7748 X25519 clamping
    out[0] &= 248;
    out[31] &= 127;
    out[31] |= 64;
    ZeroizingKey32(out)
}

/// Loads the effective client private key for connecting to `server_pub` with `purpose`
/// (`"forward"` or `"ping"`). Explicit `LATTICE_TAILCAT_CLIENT_KEY` env overrides bypass scoping.
fn load_client_key_for_peer(server_pub: &[u8; 32], purpose: &str) -> Result<ZeroizingKey32, String> {
    if read_env_secret("LATTICE_TAILCAT_CLIENT_KEY").is_some() {
        let (exact_priv, _) = load_or_create_client_keypair()?;
        return Ok(exact_priv);
    }
    let (base_priv, _) = load_or_create_client_keypair()?;
    Ok(derive_scoped_client_key(&base_priv.0, server_pub, purpose))
}

/// Loads or creates the persistent client Tailcat keypair (`~/.config/lattice/tailcat/client.json`).
fn load_or_create_client_keypair() -> Result<(ZeroizingKey32, String), String> {
    if let Some(env_priv) = read_env_secret("LATTICE_TAILCAT_CLIENT_KEY") {
        let pk = decode_private_key_32(env_priv.as_str())?;
        let pub_s = format_nodekey(&x25519_public(&pk.0));
        return Ok((pk, pub_s));
    }
    let path = client_key_file_path();
    reject_if_symlink(&path)?;
    if path.exists() {
        let (priv_k, _psk, pub_s) = load_keypair_raw(&path)?;
        return Ok((priv_k, pub_s));
    }
    let (priv_k, psk) = generate_random_keypair();
    let pub_s = write_persisted_key(&path, &priv_k.0, &psk.0)?;
    Ok((priv_k, pub_s))
}

/// Returns this host's persistent Tailcat client `nodekey:<64-hex>` public key
/// (creating `~/.config/lattice/tailcat/client.json` with `0600` perms on first use).
pub fn client_identity_pubkey() -> Result<String, String> {
    let (_priv_k, pub_s) = load_or_create_client_keypair()?;
    Ok(pub_s)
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
) -> Result<Value, String> {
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

    let effective_seed = seed
        .map(|s| s.trim().to_string())
        .or_else(|| env_seed.as_ref().map(|s| s.as_str().trim().to_string()));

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

    if priv_bytes.is_none()
        && effective_seed.is_none()
        && let Some(ref psk_b) = psk_bytes
        && let Some(existing_priv) = read_existing_private_key_32(key_path)
        && constant_time_eq_slice(&existing_priv.0, &psk_b.0)
    {
        return Err(
            "Tailcat preshared key rejected: PSK must be independent of and distinct from the WireGuard private key"
                .to_string(),
        );
    }

    if pqc_required() && priv_bytes.is_some() && psk_bytes.is_none() && effective_seed.is_none() {
        return Err(
            "LATTICE_PQC_REQUIRED=1: explicit private_key requires an independent 256-bit preshared_key (or seed) so PSK cannot be recomputed from a quantum-recovered Curve25519 private key"
                .to_string(),
        );
    }

    let (final_priv, final_psk, source) = if priv_bytes.is_some() || psk_bytes.is_some() {
        let p = match priv_bytes {
            Some(pk) => pk,
            None => {
                if let Some(ref s) = effective_seed {
                    ZeroizingKey32(derive_deterministic_keys(s).0)
                } else if let Some(ep) = read_existing_private_key_32(key_path) {
                    ep
                } else {
                    return Err(
                        "--preshared-key requires --private-key, --seed, or an existing key file"
                            .to_string(),
                    );
                }
            }
        };
        let q = match psk_bytes {
            Some(psk) => psk,
            None => {
                if let Some(ref s) = effective_seed {
                    ZeroizingKey32(derive_deterministic_keys(s).1)
                } else {
                    // Security (PQC HNDL): NEVER derive the 256-bit PSK from Curve25519
                    // private_key (a quantum attacker recovering privkey via Shor's algorithm
                    // would recompute the PSK!). Generate an independent CSPRNG 256-bit PSK!
                    let (_, fresh_psk) = generate_random_keypair();
                    fresh_psk
                }
            }
        };
        (p, q, "explicit")
    } else if let Some(ref s) = effective_seed {
        let (p, q) = derive_deterministic_keys(s);
        (ZeroizingKey32(p), ZeroizingKey32(q), "seed")
    } else if key_path.exists() {
        let (p, q, _) = load_keypair_raw(key_path)?;
        (p, q, "file")
    } else {
        let (p, q) = generate_random_keypair();
        (p, q, "generated")
    };

    let pub_str = write_persisted_key(key_path, &final_priv.0, &final_psk.0)?;
    let mut val = json!({
        "key_path": key_path.display().to_string(),
        "public_key": pub_str,
        "has_preshared_key": true,
        "source": source,
    });
    if !key_path.as_os_str().is_empty() {
        let _ = validate_key_file(key_path)?;
    }
    attach_pqc_metadata(&mut val, true);
    Ok(val)
}

pub fn genkey(key_path: &Path, force: bool) -> Result<Value, String> {
    reject_if_symlink(key_path)?;
    if !force && !key_path.as_os_str().is_empty() && key_path.exists() {
        let mut meta = validate_key_file(key_path)?;
        if let Some(obj) = meta.as_object_mut() {
            obj.insert("source".to_string(), Value::String("file".to_string()));
        }
        return Ok(meta);
    }
    let (priv_k, psk) = generate_random_keypair();
    let pub_str = write_persisted_key(key_path, &priv_k.0, &psk.0)?;
    let mut val = json!({
        "key_path": key_path.display().to_string(),
        "public_key": pub_str,
        "has_preshared_key": true,
        "source": "generated",
    });
    if !key_path.as_os_str().is_empty() {
        let _ = validate_key_file(key_path)?;
    }
    attach_pqc_metadata(&mut val, true);
    Ok(val)
}

pub fn parse_address(addr: &str) -> Result<Value, String> {
    let ci = WireConnInfo::parse_addr(addr)?;
    let has_psk = ci.has_nonzero_psk();
    let server_ip = tc_addr_for_key(&ci.server_public);
    let regions_json: Vec<Value> = ci
        .regions
        .iter()
        .map(|r| {
            json!({
                "region_id": r.region_id,
                "region_code": r.region_code,
                "region_name": r.region_name,
                "nodes": r.nodes.iter().map(|n| json!({
                    "name": n.name,
                    "host_name": n.host_name,
                    "ipv4": n.ipv4,
                    "ipv6": n.ipv6,
                    "derp_port": n.derp_port,
                    "stun_port": n.stun_port,
                    "insecure_for_tests": n.insecure_for_tests,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();

    let mut val = json!({
        "server_public": format_nodekey(&ci.server_public),
        "server_disco_public": ci.server_disco_public.map(|d| format_discokey(&d)),
        "server_ip": server_ip.to_string(),
        "has_preshared_key": has_psk,
        "hybrid": ci.hybrid,
        "region_id": ci.region_id,
        "regions": regions_json,
    });
    attach_pqc_metadata(&mut val, has_psk);
    Ok(val)
}

async fn resolve_conn_info_regions(
    mut ci: WireConnInfo,
    derp_cfg: &DerpConfig,
) -> Result<WireConnInfo, String> {
    if !ci.regions.is_empty() {
        return Ok(ci);
    }
    if ci.region_id <= 0 {
        return Err("tailcat address specifies neither embedded DERP regions nor a RegionID".to_string());
    }
    if derp_cfg.mode == DerpMode::Private {
        return Err(
            "tailcat address references a public DERP RegionID, which is blocked in derp.mode=private"
                .to_string(),
        );
    }
    let url = std::env::var("LATTICE_TAILCAT_DERP_MAP_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DERP_MAP_URL.to_string());
    let map = fetch_public_derp_map(&url, "client", derp_cfg).await?;
    let key = ci.region_id.to_string();
    let reg = map
        .regions
        .get(&key)
        .or_else(|| map.regions.values().find(|r| r.region_id == ci.region_id))
        .ok_or_else(|| format!("DERP RegionID {} not found in {url}", ci.region_id))?;
    ci.regions.push(reg.to_wire_region());
    // Re-validate fetched DERP map nodes against SSRF, blocked hosts, and MITM InsecureForTests!
    let revalidated = validate_dial_addr(&ci.encode_addr(), derp_cfg)?;
    Ok(revalidated)
}

fn parse_ports_csv(csv: &str) -> Result<Vec<u16>, String> {
    let trimmed = csv.trim();
    if trimmed.is_empty() {
        return Ok(vec![3478]);
    }
    let mut ports = Vec::new();
    for raw in trimmed.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let p: u16 = s
            .parse()
            .map_err(|_| format!("invalid Tailcat port '{s}'"))?;
        if p == 0 {
            return Err("Tailcat port 0 is invalid".to_string());
        }
        let allow_priv = std::env::var("LATTICE_ALLOW_PRIVILEGED_PORT")
            .map(|v| matches!(v.trim(), "1" | "true"))
            .unwrap_or(false);
        if !allow_priv && (p == 22 || p < 1024) {
            return Err(format!(
                "refusing to expose privileged/SSH port {p} over Tailcat (only unprivileged Lattice ports >= 1024 are permitted)"
            ));
        }
        if !ports.contains(&p) {
            ports.push(p);
        }
    }
    if ports.is_empty() {
        return Ok(vec![3478]);
    }
    Ok(ports)
}

fn parse_forward_specs_csv(csv: &str) -> Result<Vec<(u16, u16)>, String> {
    let mut specs = Vec::new();
    for raw in csv.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let (l, r) = if let Some((a, b)) = s.split_once(':') {
            (
                a.trim()
                    .parse::<u16>()
                    .map_err(|_| format!("invalid local port in '{s}'"))?,
                b.trim()
                    .parse::<u16>()
                    .map_err(|_| format!("invalid remote port in '{s}'"))?,
            )
        } else {
            let p: u16 = s
                .parse()
                .map_err(|_| format!("invalid port spec '{s}'"))?;
            (p, p)
        };
        if r == 0 {
            return Err(format!("remote port 0 is invalid in '{s}'"));
        }
        specs.push((l, r));
    }
    if specs.is_empty() {
        return Err("at least one local:remote port forward spec is required".to_string());
    }
    Ok(specs)
}

fn udp_listen_port() -> u16 {
    std::env::var("LATTICE_TAILCAT_UDP_PORT")
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(DEFAULT_UDP_PORT)
}

fn build_peer_gate_from_env() -> PeerGateConfig {
    let max_active = std::env::var("LATTICE_MAX_REMOTE_CONTROLLERS")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_ACTIVE_CONTROLLERS as usize);
    let pair_window_secs = std::env::var("LATTICE_TAILCAT_PAIR_WINDOW_SECS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PAIR_WINDOW_SECS);
    let allow_multi = std::env::var("LATTICE_TAILCAT_ALLOW_MULTI_PAIR")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let strict_peer_auth = std::env::var("LATTICE_TAILCAT_STRICT_PEER_AUTH")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false);
    PeerGateConfig {
        peers_file: Some(peers_file_path()),
        max_active_controllers: max_active,
        pair_once: !allow_multi,
        pair_window_secs,
        strict_peer_auth,
    }
}

fn emit_json_stdout(val: &Value) {
    if let Ok(line) = serde_json::to_string(val) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

pub fn ping(addr: &str, until_direct: bool, timeout_ms: i64) -> Result<Value, String> {
    let derp_cfg = DerpConfig::load()?;
    derp_cfg.validate_effective()?;
    let ci = validate_dial_addr(addr, &derp_cfg)?;
    let client_priv = load_client_key_for_peer(&ci.server_public, "ping")?;
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) as u64);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("create tokio runtime: {e}"))?;

    rt.block_on(async move {
        let resolved_ci = resolve_conn_info_regions(ci, &derp_cfg).await?;
        let (client, mut stats) = ClientHandle::connect(
            resolved_ci,
            client_priv.0,
            derp_cfg,
            udp_listen_port(),
            timeout,
        )
        .await?;

        if until_direct && !stats.direct {
            let deadline = std::time::Instant::now() + timeout;
            while std::time::Instant::now() < deadline && !stats.direct {
                if let Ok(dp) = client.disco_ping(Duration::from_millis(1000)).await {
                    stats = dp;
                    if stats.direct {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }

        let mut val = json!({
            "ok": true,
            "latency_ms": stats.latency_ms,
            "direct": stats.direct,
            "endpoint": stats.endpoint,
            "derp_region_id": stats.derp_region_id,
            "derp_region_code": stats.derp_region_code,
            "engine": version(),
        });
        attach_pqc_metadata(&mut val, true);
        Ok(val)
    })
}

/// Start the 100% pure-Rust Tailcat server synchronously (blocks until SIGINT/SIGTERM),
/// printing `{"listenAddr":"tc...","ports":[...]}` to stdout once bound.
/// Applies gVisor-like OS sandboxing (`apply_network_service_sandbox`) after startup!
pub fn serve(key_path: &Path, regenerate: bool, ports_csv: &str) -> Result<(), String> {
    lattice_core::platform::harden_process_anti_dump();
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
    let (node_priv, psk) = if has_env_override {
        let _ = setkey(
            &effective_path,
            env_seed.as_ref().map(|s| s.as_str()),
            env_priv.as_ref().map(|s| s.as_str()),
            env_psk.as_ref().map(|s| s.as_str()),
        )?;
        if !effective_path.as_os_str().is_empty() {
            let (p, q, _) = load_keypair_raw(&effective_path)?;
            (p, q)
        } else if let Some(ref s) = env_seed {
            let (p, q) = derive_deterministic_keys(s.as_str());
            (ZeroizingKey32(p), ZeroizingKey32(q))
        } else {
            return Err("key_path required when serving with env key overrides".to_string());
        }
    } else if !effective_path.as_os_str().is_empty() {
        if !regenerate && effective_path.exists() {
            let (p, q, _) = load_keypair_raw(&effective_path)?;
            (p, q)
        } else {
            let _ = genkey(&effective_path, regenerate)?;
            let (p, q, _) = load_keypair_raw(&effective_path)?;
            (p, q)
        }
    } else {
        generate_random_keypair()
    };

    drop(env_priv_bytes);
    drop(env_psk_bytes);
    drop(env_seed);
    drop(env_priv);
    drop(env_psk);

    let allowed_ports = parse_ports_csv(ports_csv)?;
    let derp_cfg = DerpConfig::load()?;
    derp_cfg.validate_effective()?;
    let derp_cfg_for_sbx = derp_cfg.clone();
    let peer_gate = build_peer_gate_from_env();
    let udp_port = udp_listen_port();
    let relay_only = crate::netstack::relay_only_from_env();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("create tokio runtime: {e}"))?;

    rt.block_on(async move {
        let region = select_server_derp_region(&derp_cfg).await?;
        let srv = start_server(ServerConfig {
            node_priv: node_priv.0,
            psk: psk.0,
            region,
            derp_cfg,
            allowed_ports: allowed_ports.clone(),
            udp_port,
            peer_gate,
            relay_only,
        })
        .await?;

        // Apply gVisor-like OS network-service sandbox (Linux Landlock + deny-by-default seccomp
        // allowlist + RLIMIT_CORE=0; macOS deny-default Seatbelt + PT_DENY_ATTACH)!
        let sbx_dir = tailcat_config_dir();
        let strict_sbx = std::env::var("LATTICE_SANDBOX_MODE")
            .map(|v| v.trim().eq_ignore_ascii_case("strict"))
            .unwrap_or(false);
        let extra_ro: Vec<PathBuf> = derp_cfg_for_sbx
            .servers
            .iter()
            .flat_map(|s| {
                [
                    s.ca_pem_path.as_deref(),
                    s.client_cert_path.as_deref(),
                    s.client_key_path.as_deref(),
                ]
            })
            .flatten()
            .map(PathBuf::from)
            .collect();
        let sbx_layers =
            lattice_sandbox::apply_network_service_sandbox(&sbx_dir, &extra_ro, strict_sbx)?;

        emit_json_stdout(&json!({
            "listenAddr": srv.listen_addr,
            "ports": allowed_ports,
            "engine": version(),
            "cipher": TAILCAT_PQC_CIPHER,
            "pqc_psk_enabled": true,
            "relay_only": relay_only,
            "sandbox": sbx_layers,
        }));

        let ttl_secs: Option<u64> = std::env::var("LATTICE_TAILCAT_TTL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&v| v > 0);
        let ttl_sleep = async move {
            match ttl_secs {
                Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(ttl_sleep);

        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sigusr1 = signal(SignalKind::user_defined1()).ok();
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    _ = &mut ttl_sleep => break,
                    _ = async {
                        match sigterm.as_mut() {
                            Some(s) => { s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => break,
                    _ = async {
                        match sigusr1.as_mut() {
                            Some(s) => { s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        srv.reconnect_on_wake();
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = &mut ttl_sleep => {}
            }
        }

        drop(srv);
        Ok(())
    })
}

/// Forward one or more `local:remote` TCP ports to a remote Tailcat address synchronously
/// (blocks until SIGINT/SIGTERM), printing `{"forwarding":[...]}` to stdout once bound.
pub fn forward(addr: &str, bind_addr: &str, specs_csv: &str) -> Result<(), String> {
    lattice_core::platform::harden_process_anti_dump();
    let derp_cfg = DerpConfig::load()?;
    derp_cfg.validate_effective()?;
    let derp_cfg_for_sbx = derp_cfg.clone();
    let ci = validate_dial_addr(addr, &derp_cfg)?;
    let specs = parse_forward_specs_csv(specs_csv)?;
    let client_priv = load_client_key_for_peer(&ci.server_public, "forward")?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("create tokio runtime: {e}"))?;

    rt.block_on(async move {
        let resolved_ci = resolve_conn_info_regions(ci, &derp_cfg).await?;
        let (client, stats) = ClientHandle::connect(
            resolved_ci,
            client_priv.0,
            derp_cfg,
            udp_listen_port(),
            Duration::from_secs(15),
        )
        .await?;

        let mut bound_list = Vec::with_capacity(specs.len());
        for (local_port, remote_port) in specs {
            let bound = client
                .spawn_tcp_forwarder(bind_addr, local_port, remote_port)
                .await?;
            bound_list.push(json!({
                "local": bound.to_string(),
                "local_port": bound.port(),
                "remote": remote_port,
                "remote_port": remote_port,
            }));
        }

        // Apply gVisor-like OS network-service sandbox after sockets are bound!
        let sbx_dir = tailcat_config_dir();
        let strict_sbx = std::env::var("LATTICE_SANDBOX_MODE")
            .map(|v| v.trim().eq_ignore_ascii_case("strict"))
            .unwrap_or(false);
        let extra_ro: Vec<PathBuf> = derp_cfg_for_sbx
            .servers
            .iter()
            .flat_map(|s| {
                [
                    s.ca_pem_path.as_deref(),
                    s.client_cert_path.as_deref(),
                    s.client_key_path.as_deref(),
                ]
            })
            .flatten()
            .map(PathBuf::from)
            .collect();
        let sbx_layers =
            lattice_sandbox::apply_network_service_sandbox(&sbx_dir, &extra_ro, strict_sbx)?;

        emit_json_stdout(&json!({
            "forwarding": bound_list,
            "engine": version(),
            "latency_ms": stats.latency_ms,
            "direct": stats.direct,
            "relay_only": crate::netstack::relay_only_from_env(),
            "derp_region_id": stats.derp_region_id,
            "sandbox": sbx_layers,
        }));
        emit_json_stdout(&json!({
            "event": "ready",
            "latency_ms": stats.latency_ms,
        }));
        emit_json_stdout(&json!({
            "event": if stats.direct { "direct" } else { "derp" },
            "direct": stats.direct,
            "endpoint": stats.endpoint,
            "derp_region_id": stats.derp_region_id,
            "derp_region_code": stats.derp_region_code,
            "latency_ms": stats.latency_ms,
        }));

        // Periodic 20s DiscoPing keeps NAT pinholes warm & reports direct-path upgrades to Web UI
        let mut path_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(20),
            Duration::from_secs(20),
        );
        path_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_direct = stats.direct;
        let mut last_endpoint = stats.endpoint.clone();

        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sigusr1 = signal(SignalKind::user_defined1()).ok();
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    _ = async {
                        match sigterm.as_mut() {
                            Some(s) => { s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => break,
                    _ = async {
                        match sigusr1.as_mut() {
                            Some(s) => { s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        if let Ok(st) = client.wake_and_recover(Duration::from_secs(6)).await {
                            emit_json_stdout(&json!({
                                "event": "reconnected",
                                "mode": "wake",
                                "direct": st.direct,
                                "endpoint": st.endpoint,
                                "derp_region_id": st.derp_region_id,
                                "derp_region_code": st.derp_region_code,
                                "latency_ms": st.latency_ms,
                            }));
                            last_direct = st.direct;
                            last_endpoint = st.endpoint;
                        }
                    }
                    _ = path_tick.tick() => {
                        if let Ok(st) = client.disco_ping(Duration::from_secs(3)).await
                            && (st.direct != last_direct || st.endpoint != last_endpoint)
                        {
                            let fell_back = last_direct && !st.direct;
                            let prev_ep = last_endpoint.clone();
                            last_direct = st.direct;
                            last_endpoint = st.endpoint.clone();
                            emit_json_stdout(&json!({
                                "event": if st.direct {
                                    "direct"
                                } else if fell_back {
                                    "derp_fallback"
                                } else {
                                    "derp"
                                },
                                "direct": st.direct,
                                "fallback": fell_back,
                                "previous_endpoint": if fell_back { prev_ep } else { None },
                                "endpoint": st.endpoint,
                                "derp_region_id": st.derp_region_id,
                                "derp_region_code": st.derp_region_code,
                                "latency_ms": st.latency_ms,
                            }));
                        }
                    }
                }
            }
        }
        #[cfg(not(unix))]
        {
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => break,
                    _ = path_tick.tick() => {
                        if let Ok(st) = client.disco_ping(Duration::from_secs(3)).await
                            && (st.direct != last_direct || st.endpoint != last_endpoint)
                        {
                            let fell_back = last_direct && !st.direct;
                            let prev_ep = last_endpoint.clone();
                            last_direct = st.direct;
                            last_endpoint = st.endpoint.clone();
                            emit_json_stdout(&json!({
                                "event": if st.direct {
                                    "direct"
                                } else if fell_back {
                                    "derp_fallback"
                                } else {
                                    "derp"
                                },
                                "direct": st.direct,
                                "fallback": fell_back,
                                "previous_endpoint": if fell_back { prev_ep } else { None },
                                "endpoint": st.endpoint,
                                "derp_region_id": st.derp_region_id,
                                "derp_region_code": st.derp_region_code,
                                "latency_ms": st.latency_ms,
                            }));
                        }
                    }
                }
            }
        }

        drop(client);
        Ok(())
    })
}

/// Live-test a saved self-hosted private DERP server (TLS, auth key, HTTP 101, `DERP🔑` magic).
pub fn test_derp_server(name_or_id: &str) -> Result<Value, String> {
    let cfg = DerpConfig::load()?;
    let target = name_or_id.trim();
    let srv = if target.is_empty() {
        cfg.active_private_server()
            .cloned()
            .ok_or_else(|| "no active private DERP server configured".to_string())?
    } else {
        cfg.servers
            .iter()
            .find(|s| {
                s.id.eq_ignore_ascii_case(target)
                    || s.name.eq_ignore_ascii_case(target)
                    || s.hostname
                        .as_deref()
                        .is_some_and(|h| h.eq_ignore_ascii_case(target))
            })
            .cloned()
            .ok_or_else(|| {
                format!(
                    "private DERP server '{target}' not found (run `lattice tailcat derp list`)"
                )
            })?
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("create tokio runtime: {e}"))?;
    Ok(rt.block_on(derp::test_private_derp_server(&srv, &cfg)))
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
    fn pure_rust_tailcat_version_and_genkey_work_without_go_or_external_binary() {
        assert_eq!(version(), "tailcat-rust/1.0.0");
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
        assert!(generated.get("preshared_key").is_none());
        assert!(generated.get("private_key").is_none());

        let reloaded = genkey(&key_path, false).expect("reload succeeds");
        assert_eq!(reloaded["public_key"], generated["public_key"]);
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

        assert_eq!(r1["public_key"], r2["public_key"]);
        assert_eq!(r1["source"], "seed");
        assert_ne!(r1["public_key"], r3["public_key"]);
        assert_eq!(
            std::fs::read_to_string(&p1).unwrap(),
            std::fs::read_to_string(&p2).unwrap()
        );

        let raw_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&p1).unwrap()).unwrap();
        let priv_txt = raw_json["private_key"].as_str().unwrap();
        let psk_txt = raw_json["preshared_key"].as_str().unwrap();
        let p4 = dir.join("explicit.json");
        let r4 = setkey(&p4, None, Some(priv_txt), Some(psk_txt)).expect("explicit keys");
        assert_eq!(r4["public_key"], r1["public_key"]);
        assert_eq!(r4["source"], "explicit");

        assert!(setkey(&dir.join("bad.json"), None, Some("not-a-valid-key"), None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_zero_and_weak_preshared_keys_are_explicitly_rejected() {
        let dir = unique_test_dir("reject-psk");
        let base_path = dir.join("base.json");
        let _ = genkey(&base_path, true).expect("seed base key");
        let raw_json: Value =
            serde_json::from_str(&std::fs::read_to_string(&base_path).unwrap()).unwrap();
        let priv_txt = raw_json["private_key"].as_str().unwrap();

        let all_zero_prefixed = format!("psk:{}", "0".repeat(64));
        let repeated_byte = format!("psk:{}", "aa".repeat(32));
        let low_entropy_pattern = format!("psk:{}", "01020304".repeat(8));
        let dup_halves = format!("psk:{}", "0123456789abcdef1032547698badcfe".repeat(2));

        assert!(validate_preshared_key(&all_zero_prefixed).unwrap_err().contains("all-zero"));
        assert!(validate_preshared_key(&repeated_byte).is_err());
        assert!(validate_preshared_key(&low_entropy_pattern).is_err());
        assert!(validate_preshared_key(&dup_halves).is_err());

        let target = dir.join("rejected.json");
        assert!(setkey(&target, None, Some(priv_txt), Some(&all_zero_prefixed)).is_err());
        assert!(!target.exists());

        let priv_hex = priv_txt.strip_prefix("privkey:").unwrap();
        let same_as_priv = format!("psk:{priv_hex}");
        assert!(
            setkey(&target, None, Some(priv_txt), Some(&same_as_priv))
                .unwrap_err()
                .contains("distinct")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn existing_key_file_missing_or_zero_psk_fails_closed_until_reprovisioned() {
        let dir = unique_test_dir("legacy-key");
        let valid_path = dir.join("valid.json");
        let _ = genkey(&valid_path, true).expect("create valid key");
        let valid_doc: Value =
            serde_json::from_str(&std::fs::read_to_string(&valid_path).unwrap()).unwrap();
        let priv_txt = valid_doc["private_key"].as_str().unwrap();
        let pub_txt = valid_doc["public_key"].as_str().unwrap();
        let valid_psk = valid_doc["preshared_key"].as_str().unwrap();

        let missing_psk_path = dir.join("missing-psk.json");
        std::fs::write(
            &missing_psk_path,
            json!({ "private_key": priv_txt, "public_key": pub_txt }).to_string(),
        )
        .unwrap();
        assert!(genkey(&missing_psk_path, false).is_err());
        assert!(validate_key_file(&missing_psk_path).is_err());
        assert!(serve(&missing_psk_path, false, "3478").is_err());

        let repaired = setkey(&missing_psk_path, None, None, Some(valid_psk)).expect("repair");
        assert_eq!(repaired["pqc_psk_enabled"], true);
        assert!(validate_key_file(&missing_psk_path).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zeroization_and_pqc_env_parser_and_symlink_rejection_work() {
        let mut secret = [0xA5u8; 32];
        zeroize_bytes(&mut secret);
        assert_eq!(secret, [0u8; 32]);

        assert!(pqc_required_from(Some("1")));
        assert!(pqc_required_from(Some("true")));
        assert!(!pqc_required_from(Some("0")));

        #[cfg(unix)]
        {
            let dir = unique_test_dir("symlink");
            let real = dir.join("real.json");
            let link = dir.join("link.json");
            let _ = genkey(&real, true).expect("real key");
            std::os::unix::fs::symlink(&real, &link).expect("create symlink");
            assert!(validate_key_file(&link).is_err());
            assert!(genkey(&link, false).is_err());
            assert!(serve(&link, false, "3478").is_err());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
