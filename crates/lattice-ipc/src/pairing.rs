//! Pure-Rust Copy-Paste mTLS Certificate Pairing Bundles (`ltmtls1:...`) & Setup Guide (ADR-0024).
//!
//! Built directly on `crate::x509` + `ring` (`PBKDF2-HMAC-SHA256` + `ChaCha20-Poly1305`)
//! with ZERO external crypto dependencies.
//!
//! - Generates a host PKI (if missing) + dedicated scoped Web UI client certificate (`CN=lattice-ui-<label>`)
//!   purely in memory so the Web UI client private key is NEVER written to the remote host's disk.
//! - Encodes as either a plaintext or passphrase-encrypted `ltmtls1:<base64url>` bundle that
//!   can be pasted in one step into the Web UI (`MtlsConnectionSection`) to auto-populate
//!   CA cert, client cert, client private key, mTLS port, SAN, and pinned server SHA-256 fingerprint.

use std::fs;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::Path;

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::pbkdf2::{self, PBKDF2_HMAC_SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::x509::{CertRole, KeyAlg, init_pki_dir, inspect_cert_pem, issue_leaf};

pub const PAIRING_BUNDLE_PREFIX: &str = "ltmtls1:";
const PAIRING_PBKDF2_ITERS: u32 = 200_000;
const PAIRING_AAD: &[u8] = b"lattice-mtls-pairing-bundle-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MtlsPairingPayload {
    pub v: u32,
    pub host_label: String,
    pub server_name: String,
    pub mtls_port: u16,
    pub server_fingerprint_sha256: String,
    pub ca_fingerprint_sha256: String,
    pub client_cn: String,
    pub client_fingerprint_sha256: String,
    pub not_after: String,
    pub ca_pem: String,
    pub client_cert_pem: String,
    pub client_key_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PairingWireEnvelope {
    v: u32,
    enc: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    iters: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    salt_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nonce_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ct_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<MtlsPairingPayload>,
}

pub struct GeneratedPairingBundle {
    pub bundle: Zeroizing<String>,
    pub encrypted: bool,
    pub host_label: String,
    pub server_name: String,
    pub mtls_port: u16,
    pub server_fingerprint_sha256: String,
    pub ca_fingerprint_sha256: String,
    pub client_cn: String,
    pub client_fingerprint_sha256: String,
    pub not_after: String,
    pub ca_pem: String,
    pub client_cert_pem: String,
    pub client_key_pem: Zeroizing<String>,
}

/// Generates a host-to-Web-UI mTLS pairing bundle using the host's PKI in `tls_dir`.
///
/// If `tls_dir/ca.crt` or `tls_dir/ca.key` is missing, initializes the host PKI automatically
/// (`ca`, `daemon`, `ui`, `cli`). Then issues a fresh dedicated client leaf certificate
/// purely in memory (never saved to disk on the host) and encodes it as `ltmtls1:<base64url>`.
#[allow(clippy::too_many_arguments)]
pub fn generate_host_ui_pairing_bundle(
    tls_dir: &Path,
    host_label: &str,
    ui_label: &str,
    server_name: &str,
    mtls_port: u16,
    days: u32,
    alg: KeyAlg,
    passphrase: Option<&str>,
) -> Result<GeneratedPairingBundle, String> {
    let ca_cert_path = tls_dir.join("ca.crt");
    let ca_key_path = tls_dir.join("ca.key");
    let server_cert_path = tls_dir.join("ui.crt");

    if !ca_cert_path.exists() || !ca_key_path.exists() || !server_cert_path.exists() {
        let machine_id = if !host_label.trim().is_empty() {
            host_label.trim()
        } else {
            "localhost"
        };
        let _ = init_pki_dir(tls_dir, machine_id, 3650, days.max(365), alg, false)?;
    }

    let ca_pem = fs::read_to_string(&ca_cert_path)
        .map_err(|e| format!("read {}: {e}", ca_cert_path.display()))?;
    let ca_key_pem = Zeroizing::new(
        fs::read_to_string(&ca_key_path)
            .map_err(|e| format!("read {}: {e}", ca_key_path.display()))?,
    );
    let server_pem = fs::read_to_string(&server_cert_path)
        .map_err(|e| format!("read {}: {e}", server_cert_path.display()))?;

    let ca_meta = inspect_cert_pem(&ca_pem)?;
    let server_meta = inspect_cert_pem(&server_pem)?;

    let safe_ui: String = ui_label
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    let client_cn = if safe_ui.is_empty() {
        "lattice-ui-peer".to_string()
    } else {
        format!("lattice-ui-{safe_ui}")
    };

    let san_dns = vec!["localhost".to_string()];
    let san_ips: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap()];
    let leaf = issue_leaf(
        &ca_pem,
        &ca_key_pem,
        &client_cn,
        CertRole::Client,
        &san_dns,
        &san_ips,
        days.clamp(1, 3650),
        alg,
    )?;

    let payload = MtlsPairingPayload {
        v: 1,
        host_label: host_label.trim().to_string(),
        server_name: if server_name.trim().is_empty() {
            "localhost".to_string()
        } else {
            server_name.trim().to_string()
        },
        mtls_port,
        server_fingerprint_sha256: server_meta.fingerprint_sha256.clone(),
        ca_fingerprint_sha256: ca_meta.fingerprint_sha256.clone(),
        client_cn: leaf.subject_cn.clone(),
        client_fingerprint_sha256: leaf.fingerprint_sha256.clone(),
        not_after: leaf.not_after_rfc3339.clone(),
        ca_pem: ca_pem.clone(),
        client_cert_pem: leaf.cert_pem.clone(),
        client_key_pem: leaf.key_pem.as_str().to_string(),
    };

    let encrypted = passphrase.is_some_and(|p| !p.is_empty());
    let bundle = encode_pairing_bundle(&payload, passphrase)?;

    Ok(GeneratedPairingBundle {
        bundle,
        encrypted,
        host_label: payload.host_label,
        server_name: payload.server_name,
        mtls_port,
        server_fingerprint_sha256: server_meta.fingerprint_sha256,
        ca_fingerprint_sha256: ca_meta.fingerprint_sha256,
        client_cn: leaf.subject_cn,
        client_fingerprint_sha256: leaf.fingerprint_sha256,
        not_after: leaf.not_after_rfc3339,
        ca_pem,
        client_cert_pem: leaf.cert_pem,
        client_key_pem: leaf.key_pem,
    })
}

pub fn encode_pairing_bundle(
    payload: &MtlsPairingPayload,
    passphrase: Option<&str>,
) -> Result<Zeroizing<String>, String> {
    let env = if let Some(pass) = passphrase.filter(|p| !p.is_empty()) {
        let rng = SystemRandom::new();
        let mut salt = [0u8; 16];
        let mut nonce_bytes = [0u8; 12];
        rng.fill(&mut salt)
            .map_err(|_| "CSPRNG failure generating salt".to_string())?;
        rng.fill(&mut nonce_bytes)
            .map_err(|_| "CSPRNG failure generating nonce".to_string())?;

        let mut key_bytes = Zeroizing::new([0u8; 32]);
        pbkdf2::derive(
            PBKDF2_HMAC_SHA256,
            NonZeroU32::new(PAIRING_PBKDF2_ITERS).unwrap(),
            &salt,
            pass.as_bytes(),
            &mut *key_bytes,
        );
        let unbound = UnboundKey::new(&CHACHA20_POLY1305, &*key_bytes)
            .map_err(|_| "AEAD key init failed".to_string())?;
        let key = LessSafeKey::new(unbound);
        let mut plaintext = Zeroizing::new(
            serde_json::to_vec(payload).map_err(|e| format!("serialize pairing payload: {e}"))?,
        );
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        key.seal_in_place_append_tag(nonce, Aad::from(PAIRING_AAD), &mut *plaintext)
            .map_err(|_| "AEAD encryption failed".to_string())?;

        PairingWireEnvelope {
            v: 1,
            enc: true,
            kdf: Some("pbkdf2-sha256".to_string()),
            iters: Some(PAIRING_PBKDF2_ITERS),
            salt_b64: Some(b64url_encode(&salt)),
            nonce_b64: Some(b64url_encode(&nonce_bytes)),
            ct_b64: Some(b64url_encode(&plaintext)),
            payload: None,
        }
    } else {
        PairingWireEnvelope {
            v: 1,
            enc: false,
            kdf: None,
            iters: None,
            salt_b64: None,
            nonce_b64: None,
            ct_b64: None,
            payload: Some(payload.clone()),
        }
    };

    let json_bytes = Zeroizing::new(
        serde_json::to_vec(&env).map_err(|e| format!("serialize pairing envelope: {e}"))?,
    );
    Ok(Zeroizing::new(format!(
        "{PAIRING_BUNDLE_PREFIX}{}",
        b64url_encode(&json_bytes)
    )))
}

pub fn decode_pairing_bundle(
    raw: &str,
    passphrase: Option<&str>,
) -> Result<MtlsPairingPayload, String> {
    let trimmed = raw.trim();
    let encoded = trimmed.strip_prefix(PAIRING_BUNDLE_PREFIX).ok_or_else(|| {
        format!("invalid mTLS pairing bundle (must start with '{PAIRING_BUNDLE_PREFIX}')")
    })?;
    let json_bytes = Zeroizing::new(b64url_decode(encoded)?);
    let env: PairingWireEnvelope = serde_json::from_slice(&json_bytes)
        .map_err(|e| format!("invalid pairing bundle JSON: {e}"))?;
    if env.v != 1 {
        return Err(format!("unsupported pairing bundle version {}", env.v));
    }
    if !env.enc {
        return env
            .payload
            .ok_or_else(|| "plaintext pairing bundle missing payload".to_string());
    }
    let pass = passphrase
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "this mTLS pairing bundle is encrypted — passphrase required".to_string())?;
    let iters = env.iters.unwrap_or(PAIRING_PBKDF2_ITERS).clamp(10_000, 2_000_000);
    let salt = b64url_decode(env.salt_b64.as_deref().ok_or("missing salt")?)?;
    let nonce_vec = b64url_decode(env.nonce_b64.as_deref().ok_or("missing nonce")?)?;
    if nonce_vec.len() != 12 {
        return Err("invalid AEAD nonce length".to_string());
    }
    let mut nonce_arr = [0u8; 12];
    nonce_arr.copy_from_slice(&nonce_vec);
    let mut ct = Zeroizing::new(b64url_decode(
        env.ct_b64.as_deref().ok_or("missing ciphertext")?,
    )?);

    let mut key_bytes = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(
        PBKDF2_HMAC_SHA256,
        NonZeroU32::new(iters).unwrap(),
        &salt,
        pass.as_bytes(),
        &mut *key_bytes,
    );
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &*key_bytes)
        .map_err(|_| "AEAD key init failed".to_string())?;
    let key = LessSafeKey::new(unbound);
    let pt = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_arr),
            Aad::from(PAIRING_AAD),
            &mut ct,
        )
        .map_err(|_| "wrong passphrase or tampered mTLS pairing bundle".to_string())?;
    serde_json::from_slice(pt).map_err(|e| format!("parse decrypted pairing payload: {e}"))
}

/// Concise, actionable certificate generation & mTLS pairing guide (`lattice tls guide`).
pub fn tls_guide_text() -> &'static str {
    r#"Lattice TLS 1.3 + PQC (X25519MLKEM768) mTLS Setup & Pairing Guide
===================================================================

1. ONE-COMMAND SETUP — Tailcat + Fail-Shut mTLS (Recommended)
   On the REMOTE host:
     lattice up --mtls
   This initializes ~/.config/lattice/tls (0600) if needed, enables fail-shut
   TLS 1.3 PQC mTLS, starts Tailcat on the mTLS port, and prints BOTH copy-paste
   values you need:
     Tailcat key : tc...
     Client cert : ltmtls1:...

   In the Lattice Web UI (Settings -> PCs & devices -> Add Computer -> Tailcat):
     1) Paste the Tailcat key (`tc...`).
     2) Toggle mTLS ON and paste the Client cert (`ltmtls1:...`).
        CA cert, client cert, private key, mTLS port, SAN, pinned SHA-256
        fingerprint, and Require mTLS (fail-shut) fill in automatically.
     3) Click Connect (or Test mTLS right in Settings -> PCs & devices).

2. TWO-COMMAND PAIRING OR ENCRYPTED BUNDLE
   On the REMOTE host:
     lattice tls pair --label my-laptop --passphrase "choose-a-strong-passphrase"
     lattice up --mtls
   Or print raw PEM blocks instead of `ltmtls1:...`:
     lattice tls pair --label my-laptop --format pem

3. MANUAL / ENTERPRISE CA (OpenSSL)
   Requirements enforced by Lattice:
     - TLS 1.3 ONLY (256-bit ciphers + X25519MLKEM768 PQC preferred)
     - Private CA with BasicConstraints CA:TRUE
     - Server cert: EKU=serverAuth, SAN=DNS:localhost,IP:127.0.0.1 (or custom --san)
     - Client cert: EKU=clientAuth, CN=lattice-ui-<name>

   Import into Lattice:
     lattice tls import --ca ca.crt --cert server.crt --key server.key
     lattice tls enable
     lattice tls test

4. FAIL-SHUT POLICY (Default whenever mTLS is ON)
   When mTLS is enabled, connections fail shut (zero plaintext fallback) until
   mTLS is fixed, mTLS is turned off, or `mtls_required` is explicitly disabled
   (`lattice tls enable --allow-fallback` or toggle "Require mTLS (fail-shut)" OFF).
"#
}

fn b64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
    }
    out
}

fn b64url_decode(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.trim().trim_end_matches('=').as_bytes();
    let val = |c: u8| -> Result<u32, String> {
        match c {
            b'A'..=b'Z' => Ok((c - b'A') as u32),
            b'a'..=b'z' => Ok((c - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((c - b'0' + 52) as u32),
            b'-' | b'+' => Ok(62),
            b'_' | b'/' => Ok(63),
            _ => Err(format!("invalid base64url char 0x{c:02x}")),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let n = (val(bytes[i])? << 18)
            | (val(bytes[i + 1])? << 12)
            | (val(bytes[i + 2])? << 6)
            | val(bytes[i + 3])?;
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    let rem = bytes.len() - i;
    if rem == 2 {
        let n = (val(bytes[i])? << 18) | (val(bytes[i + 1])? << 12);
        out.push(((n >> 16) & 0xff) as u8);
    } else if rem == 3 {
        let n = (val(bytes[i])? << 18) | (val(bytes[i + 1])? << 12) | (val(bytes[i + 2])? << 6);
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
    } else if rem == 1 {
        return Err("truncated base64url input".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_ui_pairing_bundle_roundtrips_encrypted_and_rejects_wrong_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let generated = generate_host_ui_pairing_bundle(
            dir.path(),
            "work-host",
            "laptop-ui",
            "localhost",
            3479,
            90,
            KeyAlg::P256,
            Some("super-secret-passphrase"),
        )
        .unwrap();
        assert!(generated.encrypted);
        assert!(generated.bundle.starts_with(PAIRING_BUNDLE_PREFIX));
        assert_eq!(generated.client_cn, "lattice-ui-laptop-ui");

        // Wrong passphrase must fail
        assert!(decode_pairing_bundle(&generated.bundle, Some("wrong")).is_err());
        assert!(decode_pairing_bundle(&generated.bundle, None).is_err());

        // Right passphrase recovers full CA + client cert + client key + pinned server fp
        let decoded =
            decode_pairing_bundle(&generated.bundle, Some("super-secret-passphrase")).unwrap();
        assert_eq!(decoded.mtls_port, 3479);
        assert_eq!(
            decoded.server_fingerprint_sha256,
            generated.server_fingerprint_sha256
        );
        assert!(decoded.client_key_pem.contains("BEGIN PRIVATE KEY"));
        assert!(decoded.ca_pem.contains("BEGIN CERTIFICATE"));
    }
}
