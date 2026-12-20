use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use fjall::Keyspace;
use lattice_core::sha256_hex;
use lattice_core::utc::UtcDateTime;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::{StorageError, decode_ks_all};

/// Hard maximum size for a single Vault secret (1 MiB — generous for PEM cert chains, blocks DB bloat).
pub const MAX_VAULT_SECRET_BYTES: usize = 1024 * 1024;

fn now_rfc3339() -> String {
    UtcDateTime::now().to_rfc3339()
}

pub const VAULT_SECRET_KINDS: &[&str] = &[
    "token",
    "api_key",
    "basic",
    "header",
    "webhook_secret",
    "ca_cert",
    "ca_key",
    "client_cert",
    "client_key",
    "server_cert",
    "server_key",
    "generic",
];

pub fn normalize_secret_name(raw: &str) -> Result<String, StorageError> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err(StorageError::InvalidInput(
            "secret name cannot be empty".into(),
        ));
    }
    if s.len() > 128 {
        return Err(StorageError::InvalidInput(
            "secret name cannot exceed 128 characters".into(),
        ));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
    {
        return Err(StorageError::InvalidInput(format!(
            "invalid secret name '{raw}': allowed characters are a-z, 0-9, '-', '_', '.', ':', '/'"
        )));
    }
    Ok(s)
}

pub fn normalize_secret_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "token" | "bearer" => "token",
        "api_key" | "apikey" => "api_key",
        "basic" | "password" => "basic",
        "header" => "header",
        "webhook_secret" | "hmac" | "signing_secret" => "webhook_secret",
        "ca_cert" | "ca" | "root_ca" => "ca_cert",
        "ca_key" | "root_ca_key" => "ca_key",
        "client_cert" | "cert" | "tls_cert" => "client_cert",
        "client_key" | "key" | "private_key" | "tls_key" => "client_key",
        "server_cert" => "server_cert",
        "server_key" => "server_key",
        _ => "generic",
    }
}

/// Public write-only metadata returned by `vault.set` and `vault.list`.
/// Intentionally contains ZERO plaintext and ZERO ciphertext bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultSecretMeta {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub description: String,
    pub origin_machine_id: String,
    pub version: u64,
    /// Non-reversible 12-hex salted SHA-256 fingerprint for rotation verification.
    pub fingerprint: String,
    pub byte_len: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredVaultSecret {
    meta: VaultSecretMeta,
    /// 12-byte ChaCha20-Poly1305 nonce (hex-encoded).
    nonce_hex: String,
    /// Authenticated ciphertext + 16-byte Poly1305 tag (hex-encoded).
    ciphertext_hex: String,
}

#[derive(Debug, Clone, Default)]
pub struct VaultSecretWriteInput {
    pub name: String,
    pub kind: Option<String>,
    pub description: String,
    /// Raw secret bytes (wrapped in Zeroizing by caller/storage).
    pub secret_bytes: Zeroizing<Vec<u8>>,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn hex_decode(hex: &str) -> Result<Vec<u8>, StorageError> {
    let h = hex.trim();
    if !h.is_ascii() || !h.len().is_multiple_of(2) {
        return Err(StorageError::InvalidInput("invalid hex in vault".into()));
    }
    let mut out = Vec::with_capacity(h.len() / 2);
    for i in (0..h.len()).step_by(2) {
        let byte = u8::from_str_radix(&h[i..i + 2], 16)
            .map_err(|_| StorageError::InvalidInput("invalid hex byte in vault".into()))?;
        out.push(byte);
    }
    Ok(out)
}

/// Loads or initializes the per-machine 256-bit ChaCha20-Poly1305 vault master key.
/// Honors `LATTICE_VAULT_MASTER_KEY` env override if set; otherwise creates `<data_dir>/state/vault.key`
/// with strict `0600` Unix permissions.
fn load_or_create_master_key(data_dir: &Path) -> Result<Zeroizing<[u8; 32]>, StorageError> {
    if let Ok(env_key) = std::env::var("LATTICE_VAULT_MASTER_KEY") {
        let trimmed = env_key.trim();
        if !trimmed.is_empty() {
            if trimmed.len() == 64
                && let Ok(raw) = hex_decode(trimmed)
                && raw.len() == 32
            {
                let mut arr = Zeroizing::new([0u8; 32]);
                arr.copy_from_slice(&raw);
                return Ok(arr);
            }
            // Derive deterministic 256-bit key from env passphrase via SHA-256
            let derived_hex = sha256_hex(format!("lattice-vault-mk-v1:{trimmed}").as_bytes());
            let raw = hex_decode(&derived_hex)?;
            let mut arr = Zeroizing::new([0u8; 32]);
            arr.copy_from_slice(&raw[..32]);
            return Ok(arr);
        }
    }

    let state_dir = data_dir.join("state");
    if let Ok(sm) = fs::symlink_metadata(&state_dir)
        && sm.file_type().is_symlink()
    {
        return Err(StorageError::InvalidInput(
            "refusing to use vault state directory: symlink detected".into(),
        ));
    }
    fs::create_dir_all(&state_dir)?;
    fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))?;
    let key_path = state_dir.join("vault.key");
    let read_existing = |kp: &Path| -> Result<Zeroizing<[u8; 32]>, StorageError> {
        let meta = fs::symlink_metadata(kp)?;
        if meta.file_type().is_symlink() {
            return Err(StorageError::InvalidInput(
                "refusing to load vault.key: symlink detected".into(),
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(kp, fs::Permissions::from_mode(0o600))?;
        }
        let raw_text = Zeroizing::new(fs::read_to_string(kp)?);
        let decoded = Zeroizing::new(hex_decode(raw_text.trim())?);
        if decoded.len() != 32 {
            return Err(StorageError::InvalidInput(
                "corrupted vault.key: expected 32 bytes".into(),
            ));
        }
        let mut arr = Zeroizing::new([0u8; 32]);
        arr.copy_from_slice(&decoded);
        Ok(arr)
    };
    if fs::symlink_metadata(&key_path).is_ok() {
        return read_existing(&key_path);
    }

    // Create master key file born strictly 0600 (zero TOCTOU world-readable window!) and install
    // via hard_link so concurrent first-init cannot overwrite an already-initialized vault.key.
    let mut arr = Zeroizing::new([0u8; 32]);
    SystemRandom::new().fill(arr.as_mut()).map_err(|_| {
        StorageError::InvalidInput("CSPRNG failure generating vault master key".into())
    })?;
    let hex_str = Zeroizing::new(hex_encode(arr.as_slice()));
    let tmp_path = state_dir.join(format!("vault.key.tmp.{}", Uuid::new_v4().simple()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)?;
        let line = Zeroizing::new(format!("{}\n", hex_str.as_str()));
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
    }
    match fs::hard_link(&tmp_path, &key_path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
            Ok(arr)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            read_existing(&key_path)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(StorageError::Io(e))
        }
    }
}

fn vault_aad(name: &str, version: u64) -> Vec<u8> {
    format!("lattice-vault:v1:{name}:{version}").into_bytes()
}

/// RFC 8439 ChaCha20-Poly1305 AEAD seal producing `[ciphertext || 16-byte Poly1305 tag]`.
fn aead_seal_with_nonce(
    key_bytes: &[u8; 32],
    nonce_bytes: [u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, StorageError> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
        .map_err(|_| StorageError::InvalidInput("invalid AEAD key".into()))?;
    let key = LessSafeKey::new(unbound);
    let mut in_out = Zeroizing::new(Vec::with_capacity(
        plaintext.len() + CHACHA20_POLY1305.tag_len(),
    ));
    in_out.extend_from_slice(plaintext);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad),
        &mut *in_out,
    )
    .map_err(|_| StorageError::InvalidInput("AEAD encryption failed".into()))?;
    Ok(in_out.to_vec())
}

/// RFC 8439 ChaCha20-Poly1305 AEAD open verifying `[ciphertext || 16-byte Poly1305 tag]`.
/// Always zeroizes the scratch buffer immediately after copying out plaintext.
fn aead_open(
    key_bytes: &[u8; 32],
    nonce_bytes: [u8; 12],
    aad: &[u8],
    ciphertext_with_tag: &[u8],
) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key_bytes)
        .map_err(|_| StorageError::InvalidInput("invalid AEAD key".into()))?;
    let key = LessSafeKey::new(unbound);
    let mut in_out = ciphertext_with_tag.to_vec();
    let res = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad),
            &mut in_out,
        )
        .map(|plain| Zeroizing::new(plain.to_vec()));
    in_out.zeroize();
    res.map_err(|_| StorageError::InvalidInput("AEAD authentication failed".into()))
}

fn secret_fingerprint(name: &str, plaintext: &[u8]) -> String {
    let mut buf = Zeroizing::new(Vec::with_capacity(name.len() + 1 + plaintext.len()));
    buf.extend_from_slice(name.as_bytes());
    buf.push(0);
    buf.extend_from_slice(plaintext);
    let digest = sha256_hex(&buf);
    digest[..12].to_string()
}

fn validate_pem_if_cert_kind(kind: &str, bytes: &[u8]) -> Result<(), StorageError> {
    if !matches!(
        kind,
        "ca_cert" | "ca_key" | "client_cert" | "client_key" | "server_cert" | "server_key"
    ) {
        return Ok(());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        StorageError::InvalidInput(format!("secret of kind '{kind}' must be valid UTF-8 PEM"))
    })?;
    if !text.contains("-----BEGIN ") || !text.contains("-----END ") {
        return Err(StorageError::InvalidInput(format!(
            "secret of kind '{kind}' must contain valid PEM block(s) (-----BEGIN ... -----END)"
        )));
    }
    Ok(())
}

/// Encrypts and stores a secret in the write-only vault using ChaCha20-Poly1305 AEAD.
/// Returns ONLY non-sensitive metadata (never plaintext or ciphertext).
pub fn set_secret(
    ks_vault: &Keyspace,
    data_dir: &Path,
    default_machine_id: &str,
    input: &VaultSecretWriteInput,
) -> Result<VaultSecretMeta, StorageError> {
    let name = normalize_secret_name(&input.name)?;
    if input.secret_bytes.is_empty() {
        return Err(StorageError::InvalidInput(
            "secret value cannot be empty".into(),
        ));
    }
    if input.secret_bytes.len() > MAX_VAULT_SECRET_BYTES {
        return Err(StorageError::InvalidInput(format!(
            "secret value exceeds maximum size of {} bytes",
            MAX_VAULT_SECRET_BYTES
        )));
    }
    let kind = normalize_secret_kind(input.kind.as_deref().unwrap_or("token"));
    validate_pem_if_cert_kind(kind, &input.secret_bytes)?;

    let existing = ks_vault
        .get(&name)?
        .and_then(|b| serde_json::from_slice::<StoredVaultSecret>(&b).ok());
    let next_ver = existing
        .as_ref()
        .map(|e| e.meta.version.saturating_add(1))
        .unwrap_or(1);

    let mk = load_or_create_master_key(data_dir)?;
    let mut nonce_bytes = [0u8; 12];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| StorageError::InvalidInput("CSPRNG failure generating AEAD nonce".into()))?;
    let aad = vault_aad(&name, next_ver);
    let ciphertext = aead_seal_with_nonce(&mk, nonce_bytes, &aad, input.secret_bytes.as_slice())?;

    let now = now_rfc3339();
    let meta = VaultSecretMeta {
        name: name.clone(),
        kind: kind.to_string(),
        description: if !input.description.trim().is_empty() {
            input.description.trim().to_string()
        } else {
            existing
                .as_ref()
                .map(|e| e.meta.description.clone())
                .unwrap_or_default()
        },
        origin_machine_id: existing
            .as_ref()
            .map(|e| e.meta.origin_machine_id.clone())
            .unwrap_or_else(|| default_machine_id.to_string()),
        version: next_ver,
        fingerprint: secret_fingerprint(&name, &input.secret_bytes),
        byte_len: input.secret_bytes.len(),
        created_at: existing
            .as_ref()
            .map(|e| e.meta.created_at.clone())
            .unwrap_or_else(|| now.clone()),
        updated_at: now,
    };

    let stored = StoredVaultSecret {
        meta: meta.clone(),
        nonce_hex: hex_encode(&nonce_bytes),
        ciphertext_hex: hex_encode(&ciphertext),
    };
    ks_vault.insert(&name, serde_json::to_vec(&stored)?)?;
    Ok(meta)
}

/// Lists write-only metadata for all stored vault secrets (ZERO plaintext/ciphertext returned).
pub fn list_secrets_meta(ks_vault: &Keyspace) -> Result<Vec<VaultSecretMeta>, StorageError> {
    let mut rows: Vec<VaultSecretMeta> = decode_ks_all::<StoredVaultSecret>(ks_vault)?
        .into_iter()
        .map(|s| s.meta)
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

/// Returns metadata ONLY for a single secret (never its value).
pub fn get_secret_meta(
    ks_vault: &Keyspace,
    name: &str,
) -> Result<VaultSecretMeta, StorageError> {
    let norm = normalize_secret_name(name)?;
    let Some(bytes) = ks_vault.get(&norm)? else {
        return Err(StorageError::NotFound(format!(
            "vault secret '{norm}' not found"
        )));
    };
    let stored: StoredVaultSecret = serde_json::from_slice(&bytes)?;
    Ok(stored.meta)
}

pub fn delete_secret(ks_vault: &Keyspace, name: &str) -> Result<bool, StorageError> {
    let norm = normalize_secret_name(name)?;
    if ks_vault.get(&norm)?.is_none() {
        return Ok(false);
    }
    ks_vault.remove(&norm)?;
    Ok(true)
}

/// INTERNAL-ONLY decryption used strictly inside the daemon's Adapter Executor right before
/// signing/sending an outbound TLS/HTTP request. NEVER exposed via any RPC or CLI command!
/// Returned buffer is wrapped in `Zeroizing<Vec<u8>>` so RAM is wiped immediately on drop.
pub fn decrypt_secret_internal_only(
    ks_vault: &Keyspace,
    data_dir: &Path,
    name: &str,
) -> Result<Zeroizing<Vec<u8>>, StorageError> {
    let norm = normalize_secret_name(name)?;
    let Some(bytes) = ks_vault.get(&norm)? else {
        return Err(StorageError::NotFound(format!(
            "vault secret '{norm}' not found"
        )));
    };
    let stored: StoredVaultSecret = serde_json::from_slice(&bytes)?;
    let nonce_vec = hex_decode(&stored.nonce_hex)?;
    let nonce_bytes: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| StorageError::InvalidInput("corrupted vault nonce length".into()))?;
    let ciphertext = hex_decode(&stored.ciphertext_hex)?;
    let mk = load_or_create_master_key(data_dir)?;
    let aad = vault_aad(&norm, stored.meta.version);
    aead_open(&mk, nonce_bytes, &aad, &ciphertext).map_err(|_| {
        StorageError::InvalidInput(format!(
            "vault secret '{norm}' failed AEAD authentication (master key mismatch or tampering)"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies RFC 8439 §2.8.2 ChaCha20-Poly1305 AEAD test vector so `ring::aead::CHACHA20_POLY1305`
    /// is guaranteed 100% wire-compatible with previously encrypted `chacha20poly1305` vault secrets.
    #[test]
    fn rfc8439_section_2_8_2_test_vector_wire_compatibility() {
        let key: [u8; 32] = hex_decode(
            "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let nonce: [u8; 12] = hex_decode("070000004041424344454647")
            .unwrap()
            .try_into()
            .unwrap();
        let aad = hex_decode("50515253c0c1c2c3c4c5c6c7").unwrap();
        let plaintext = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.";

        let expected_ciphertext = hex_decode(concat!(
            "d31a8d34648e60db7b86afbc53ef7ec2",
            "a4aded51296e08fea9e2b5a736ee62d6",
            "3dbea45e8ca9671282fafb69da92728b",
            "1a71de0a9e060b2905d6a5b67ecd3b36",
            "92ddbd7f2d778b8c9803aee328091b58",
            "fab324e4fad675945585808b4831d7bc",
            "3ff4def08e4b7a9de576d26586cec64b",
            "6116",
        ))
        .unwrap();
        let expected_tag = hex_decode("1ae10b594f09e26a7e902ecbd0600691").unwrap();
        let mut expected_combined = expected_ciphertext.clone();
        expected_combined.extend_from_slice(&expected_tag);

        let sealed = aead_seal_with_nonce(&key, nonce, &aad, plaintext).unwrap();
        assert_eq!(sealed, expected_combined);

        let opened = aead_open(&key, nonce, &aad, &expected_combined).unwrap();
        assert_eq!(opened.as_slice(), plaintext.as_slice());

        // Verify tampered ciphertext, tag, or AAD fails authentication.
        let mut bad_ct = expected_combined.clone();
        bad_ct[0] ^= 0x01;
        assert!(aead_open(&key, nonce, &aad, &bad_ct).is_err());

        let mut bad_tag = expected_combined.clone();
        *bad_tag.last_mut().unwrap() ^= 0x01;
        assert!(aead_open(&key, nonce, &aad, &bad_tag).is_err());

        let mut bad_aad = aad.clone();
        bad_aad[0] ^= 0x01;
        assert!(aead_open(&key, nonce, &bad_aad, &expected_combined).is_err());
    }
}
