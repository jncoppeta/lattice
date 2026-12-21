//! Strict TLS 1.3 mTLS configuration builders, PEM triplet loaders, and `mtls.json` discovery.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::RootCertStore;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

const MAX_PEM_FILE_BYTES: u64 = 256 * 1024;
const MAX_DISCOVERY_FILE_BYTES: u64 = 64 * 1024;

/// Returns the default Lattice TLS PKI directory:
/// `LATTICE_TLS_DIR` -> `$XDG_CONFIG_HOME/lattice/tls` -> `~/.config/lattice/tls`.
pub fn default_tls_dir() -> PathBuf {
    if let Ok(v) = env::var("LATTICE_TLS_DIR")
        && !v.trim().is_empty()
    {
        return PathBuf::from(v.trim());
    }
    lattice_core::platform::config_dir()
        .join("lattice")
        .join("tls")
}

/// Discovery manifest written atomically (`0o600`) to `<runtime_dir>/mtls.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MtlsDiscovery {
    pub version: u32,
    pub enabled: bool,
    pub required: bool,
    #[serde(default)]
    pub pqc_required: bool,
    pub min_tls_version: String,
    pub bind: String,
    pub control_tls_port: u16,
    pub pty_tls_port: u16,
    pub web_mtls_port: Option<u16>,
    pub unix_sockets_enabled: bool,
    pub ca_fingerprint_sha256: String,
    pub daemon_cert_fingerprint_sha256: String,
    pub daemon_cert_not_after: String,
    pub pid: u32,
    pub updated_at: String,
}

fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing to read symlink: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "file {} exceeds maximum size ({} > {} bytes)",
            path.display(),
            meta.len(),
            max_bytes
        ));
    }
    fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
}

/// Loads `<runtime_dir>/mtls.json`, rejecting symlinks via `symlink_metadata`.
pub fn load_mtls_discovery(runtime_dir: &Path) -> Option<MtlsDiscovery> {
    let path = runtime_dir.join("mtls.json");
    let bytes = read_regular_file_capped(&path, MAX_DISCOVERY_FILE_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically writes `<runtime_dir>/mtls.json` with `0o600` permissions, rejecting symlinks.
pub fn write_mtls_discovery(runtime_dir: &Path, info: &MtlsDiscovery) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(info)
        .map_err(|e| format!("failed to serialize mtls.json: {e}"))?;
    crate::x509::write_pem_atomic(&runtime_dir.join("mtls.json"), &bytes, 0o600)
}

/// Removes `<runtime_dir>/mtls.json` if present (never follows symlinks).
pub fn remove_mtls_discovery(runtime_dir: &Path) {
    let path = runtime_dir.join("mtls.json");
    if let Ok(meta) = fs::symlink_metadata(&path)
        && (meta.file_type().is_file() || meta.file_type().is_symlink())
    {
        let _ = fs::remove_file(&path);
    }
}

fn parse_root_store(ca_pem: &[u8]) -> Result<RootCertStore, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse CA PEM: {e}"))?;
    if certs.is_empty() {
        return Err("CA PEM contains no certificates".to_string());
    }
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots
            .add(cert)
            .map_err(|e| format!("failed to add CA cert to RootCertStore: {e}"))?;
    }
    Ok(roots)
}

fn parse_cert_chain(cert_pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse certificate chain PEM: {e}"))?;
    if certs.is_empty() {
        return Err("certificate PEM contains no certificates".to_string());
    }
    Ok(certs)
}

fn parse_private_key(key_pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
    PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|e| format!("failed to parse private key PEM: {e}"))
}

/// Preferred hybrid post-quantum TLS 1.3 key exchange group (IANA `0x11ec`).
pub const PQC_PREFERRED_KX_GROUP: &str = "X25519MLKEM768";

/// Returns `true` when `LATTICE_PQC_REQUIRED` is set to `1`, `true`, `yes`, or `on` (case-insensitive).
pub fn pqc_env_required() -> bool {
    env::var("LATTICE_PQC_REQUIRED")
        .ok()
        .map(|v| parse_pqc_required_value(&v))
        .unwrap_or(false)
}

fn parse_pqc_required_value(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Builds a `ring`-backed `rustls::crypto::CryptoProvider` configured with:
/// - **256-bit Grover-resistant TLS 1.3 cipher suites ONLY** (`TLS_AES_256_GCM_SHA384`,
///   `TLS_CHACHA20_POLY1305_SHA256`), and
/// - Hybrid post-quantum **`X25519MLKEM768`** (`0x11ec`) as the primary key exchange group
///   (exclusive when `pqc_required == true`; with classical `X25519`/`SECP384R1`/`SECP256R1`
///   fallback otherwise).
pub fn pqc_crypto_provider(pqc_required: bool) -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.cipher_suites = vec![
        rustls::crypto::ring::cipher_suite::TLS13_AES_256_GCM_SHA384,
        rustls::crypto::ring::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
    ];
    provider.kx_groups = if pqc_required {
        vec![crate::pqc::X25519MLKEM768]
    } else {
        vec![
            crate::pqc::X25519MLKEM768,
            rustls::crypto::ring::kx_group::X25519,
            rustls::crypto::ring::kx_group::SECP384R1,
            rustls::crypto::ring::kx_group::SECP256R1,
        ]
    };
    Arc::new(provider)
}

#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Builds a strict **TLS 1.3 ONLY** mTLS `rustls::ServerConfig` with hybrid PQC
/// (`X25519MLKEM768`) and 256-bit Grover-resistant cipher suites.
/// Client certificates are REQUIRED and verified exclusively against `ca_pem` (NEVER system/webpki roots).
pub fn build_mtls_server_config(
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<rustls::ServerConfig>, String> {
    build_mtls_server_config_with_provider(
        ca_pem,
        cert_pem,
        key_pem,
        pqc_crypto_provider(pqc_env_required()),
    )
}

/// Builds a strict **TLS 1.3 ONLY** mTLS `rustls::ServerConfig` using an explicit `CryptoProvider`.
pub fn build_mtls_server_config_with_provider(
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<rustls::ServerConfig>, String> {
    let roots = parse_root_store(ca_pem)?;
    let certs = parse_cert_chain(cert_pem)?;
    let key = parse_private_key(key_pem)?;

    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|e| format!("failed to build mTLS client verifier: {e}"))?;

    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("failed to configure TLS 1.3 server protocol versions: {e}"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(|e| format!("failed to configure server mTLS certificate/key: {e}"))?;

    Ok(Arc::new(cfg))
}

/// Builds a strict **TLS 1.3 ONLY** mTLS `rustls::ClientConfig` with hybrid PQC
/// (`X25519MLKEM768`) and 256-bit Grover-resistant cipher suites.
/// Server certificates are verified exclusively against `ca_pem` and client auth cert is presented.
pub fn build_mtls_client_config(
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
) -> Result<Arc<rustls::ClientConfig>, String> {
    build_mtls_client_config_with_provider(
        ca_pem,
        cert_pem,
        key_pem,
        pqc_crypto_provider(pqc_env_required()),
    )
}

/// Builds a strict **TLS 1.3 ONLY** mTLS `rustls::ClientConfig` using an explicit `CryptoProvider`.
pub fn build_mtls_client_config_with_provider(
    ca_pem: &[u8],
    cert_pem: &[u8],
    key_pem: &[u8],
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let roots = parse_root_store(ca_pem)?;
    let certs = parse_cert_chain(cert_pem)?;
    let key = parse_private_key(key_pem)?;

    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| format!("failed to configure TLS 1.3 client protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key)
        .map_err(|e| format!("failed to configure client mTLS certificate/key: {e}"))?;

    Ok(Arc::new(cfg))
}

fn non_empty_env(name: &str) -> Option<PathBuf> {
    env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Loads `(ca_pem, cert_pem, key_pem)` for a client role.
/// Checks `LATTICE_TLS_CA` / `LATTICE_TLS_CERT` / `LATTICE_TLS_KEY` first, then falls back to
/// `<tls_dir>/ca.crt` and `<tls_dir>/<role_stem>.{crt,key}` (with fallback to `cli`, then `ui`).
pub fn load_client_pem_triplet(
    tls_dir_override: Option<&Path>,
    role_stem: &str,
) -> Result<(Vec<u8>, Vec<u8>, Zeroizing<Vec<u8>>), String> {
    let tls_dir = tls_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_tls_dir);

    let ca_path = non_empty_env("LATTICE_TLS_CA").unwrap_or_else(|| tls_dir.join("ca.crt"));

    let env_cert = non_empty_env("LATTICE_TLS_CERT");
    let env_key = non_empty_env("LATTICE_TLS_KEY");

    let (cert_path, key_path) = match (env_cert, env_key) {
        (Some(c), Some(k)) => (c, k),
        (Some(c), None) => (c, tls_dir.join(format!("{role_stem}.key"))),
        (None, Some(k)) => (tls_dir.join(format!("{role_stem}.crt")), k),
        (None, None) => {
            let mut candidates: Vec<&str> = Vec::with_capacity(3);
            if !role_stem.is_empty() {
                candidates.push(role_stem);
            }
            if !candidates.contains(&"cli") {
                candidates.push("cli");
            }
            if !candidates.contains(&"ui") {
                candidates.push("ui");
            }
            let mut found = None;
            for stem in &candidates {
                let c = tls_dir.join(format!("{stem}.crt"));
                let k = tls_dir.join(format!("{stem}.key"));
                if c.exists() && k.exists() {
                    found = Some((c, k));
                    break;
                }
            }
            found.ok_or_else(|| {
                format!(
                    "no client mTLS cert/key found in {} (tried {:?})",
                    tls_dir.display(),
                    candidates
                )
            })?
        }
    };

    let ca = read_regular_file_capped(&ca_path, MAX_PEM_FILE_BYTES)?;
    let cert = read_regular_file_capped(&cert_path, MAX_PEM_FILE_BYTES)?;
    let key = Zeroizing::new(read_regular_file_capped(&key_path, MAX_PEM_FILE_BYTES)?);
    Ok((ca, cert, key))
}

/// Loads `(ca_pem, cert_pem, key_pem)` for a server role (`daemon`, `ui`, etc.).
/// Checks `LATTICE_TLS_CA` / `LATTICE_TLS_CERT` / `LATTICE_TLS_KEY` first, then
/// `<tls_dir>/ca.crt`, `<tls_dir>/<role_stem>.crt`, `<tls_dir>/<role_stem>.key`.
pub fn load_server_pem_triplet(
    tls_dir_override: Option<&Path>,
    role_stem: &str,
) -> Result<(Vec<u8>, Vec<u8>, Zeroizing<Vec<u8>>), String> {
    let tls_dir = tls_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_tls_dir);

    let ca_path = non_empty_env("LATTICE_TLS_CA").unwrap_or_else(|| tls_dir.join("ca.crt"));
    let cert_path = non_empty_env("LATTICE_TLS_CERT")
        .unwrap_or_else(|| tls_dir.join(format!("{role_stem}.crt")));
    let key_path = non_empty_env("LATTICE_TLS_KEY")
        .unwrap_or_else(|| tls_dir.join(format!("{role_stem}.key")));

    let ca = read_regular_file_capped(&ca_path, MAX_PEM_FILE_BYTES)?;
    let cert = read_regular_file_capped(&cert_path, MAX_PEM_FILE_BYTES)?;
    let key = Zeroizing::new(read_regular_file_capped(&key_path, MAX_PEM_FILE_BYTES)?);
    Ok((ca, cert, key))
}

fn env_is_one(name: &str) -> bool {
    env::var(name).map(|v| v.trim() == "1").unwrap_or(false)
}

fn parse_env_false(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Returns `true` when `LATTICE_MTLS_REQUIRED` is explicitly set to `0`/`false`/`no`/`off`.
pub fn mtls_env_required_explicit_false() -> bool {
    env::var("LATTICE_MTLS_REQUIRED")
        .ok()
        .map(|v| parse_env_false(&v))
        .unwrap_or(false)
}

/// Returns `true` when `LATTICE_MTLS_REQUIRED=1` is explicitly set.
pub fn mtls_env_required_explicit_true() -> bool {
    env_is_one("LATTICE_MTLS_REQUIRED")
}

/// Returns `true` when `LATTICE_MTLS=1` or `LATTICE_MTLS_REQUIRED=1`.
pub fn mtls_env_enabled() -> bool {
    env_is_one("LATTICE_MTLS") || mtls_env_required_explicit_true()
}

/// Returns `true` when mTLS must fail shut (no plaintext/primary fallback).
/// Whenever mTLS is enabled via env (`LATTICE_MTLS=1` or `LATTICE_MTLS_REQUIRED=1`),
/// fail-shut is the default unless `LATTICE_MTLS_REQUIRED=0` is explicitly set.
pub fn mtls_env_required() -> bool {
    mtls_env_required_explicit_true()
        || (env_is_one("LATTICE_MTLS") && !mtls_env_required_explicit_false())
}

/// Evaluates fail-shut policy for pure testing and consistent client/daemon defaults.
pub fn resolve_mtls_required_default(
    enabled: bool,
    explicit_required: bool,
    explicit_allow_fallback: bool,
) -> bool {
    if !enabled {
        return false;
    }
    explicit_required || !explicit_allow_fallback
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{CipherSuite, NamedGroup};
    use rustls_pki_types::ServerName;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::process::Command;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    fn load_temp_pki() -> (
        tempfile::TempDir,
        Vec<u8>,
        Vec<u8>,
        Zeroizing<Vec<u8>>,
        Vec<u8>,
        Zeroizing<Vec<u8>>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        crate::x509::init_pki_dir(
            dir.path(),
            "pqc-test",
            365,
            30,
            crate::x509::KeyAlg::P256,
            true,
        )
        .expect("init_pki_dir");
        let (ca, srv_cert, srv_key) =
            load_server_pem_triplet(Some(dir.path()), "daemon").expect("server triplet");
        let (_, cli_cert, cli_key) =
            load_client_pem_triplet(Some(dir.path()), "cli").expect("client triplet");
        (dir, ca, srv_cert, srv_key, cli_cert, cli_key)
    }

    #[test]
    fn mtls_fail_shut_is_default_whenever_mtls_is_enabled() {
        assert!(!resolve_mtls_required_default(false, false, false));
        assert!(resolve_mtls_required_default(true, false, false));
        assert!(resolve_mtls_required_default(true, true, false));
        assert!(!resolve_mtls_required_default(true, false, true));
        assert!(resolve_mtls_required_default(true, true, true));
        assert!(parse_env_false("0"));
        assert!(parse_env_false("false"));
        assert!(parse_env_false("OFF"));
        assert!(!parse_env_false("1"));
        assert!(!parse_env_false("true"));
    }

    #[tokio::test]
    async fn rust_tls13_mtls_negotiates_x25519mlkem768_and_aes256_gcm() {
        // Verify PQC crypto provider policy invariants directly.
        assert_eq!(PQC_PREFERRED_KX_GROUP, "X25519MLKEM768");
        assert!(!crate::pqc::X25519MLKEM768.usable_for_version(rustls::ProtocolVersion::TLSv1_2));
        assert!(crate::pqc::X25519MLKEM768.usable_for_version(rustls::ProtocolVersion::TLSv1_3));

        for required in [false, true] {
            let prov = pqc_crypto_provider(required);
            let suites: Vec<CipherSuite> = prov.cipher_suites.iter().map(|s| s.suite()).collect();
            assert_eq!(
                suites,
                vec![
                    CipherSuite::TLS13_AES_256_GCM_SHA384,
                    CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
                ],
                "only 256-bit Grover-resistant TLS 1.3 cipher suites may be enabled"
            );
            let groups: Vec<NamedGroup> = prov.kx_groups.iter().map(|g| g.name()).collect();
            if required {
                assert_eq!(groups, vec![NamedGroup::X25519MLKEM768]);
            } else {
                assert_eq!(
                    groups,
                    vec![
                        NamedGroup::X25519MLKEM768,
                        NamedGroup::X25519,
                        NamedGroup::secp384r1,
                        NamedGroup::secp256r1,
                    ]
                );
            }
        }

        let (_dir, ca, srv_cert, srv_key, cli_cert, cli_key) = load_temp_pki();

        let srv_cfg =
            build_mtls_server_config(&ca, &srv_cert, &srv_key).expect("build server config");
        let cli_cfg =
            build_mtls_client_config(&ca, &cli_cert, &cli_key).expect("build client config");

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let acceptor = TlsAcceptor::from(srv_cfg);

        let srv_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut tls = acceptor.accept(tcp).await.expect("tls accept");
            let conn = tls.get_ref().1;
            let kx = conn
                .negotiated_key_exchange_group()
                .expect("server negotiated kx group")
                .name();
            let suite = conn
                .negotiated_cipher_suite()
                .expect("server negotiated cipher suite")
                .suite();
            let mut buf = [0u8; 4];
            tls.read_exact(&mut buf).await.expect("read ping");
            assert_eq!(&buf, b"ping");
            tls.write_all(b"pong").await.expect("write pong");
            tls.shutdown().await.expect("shutdown");
            (kx, suite)
        });

        let tcp = TcpStream::connect(addr).await.expect("connect");
        let connector = TlsConnector::from(cli_cfg);
        let server_name = ServerName::try_from("localhost").expect("server_name");
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .expect("tls connect");

        let cli_kx = tls
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .expect("client negotiated kx group")
            .name();
        let cli_suite = tls
            .get_ref()
            .1
            .negotiated_cipher_suite()
            .expect("client negotiated cipher suite")
            .suite();
        assert_eq!(cli_kx, NamedGroup::X25519MLKEM768);
        assert_eq!(cli_suite, CipherSuite::TLS13_AES_256_GCM_SHA384);

        tls.write_all(b"ping").await.expect("write ping");
        let mut resp = [0u8; 4];
        tls.read_exact(&mut resp).await.expect("read pong");
        assert_eq!(&resp, b"pong");

        let (srv_kx, srv_suite) = srv_task.await.expect("server task");
        assert_eq!(srv_kx, NamedGroup::X25519MLKEM768);
        assert_eq!(srv_suite, CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    #[tokio::test]
    async fn pqc_required_rejects_classical_only_x25519_peer() {
        let (_dir, ca, srv_cert, srv_key, cli_cert, cli_key) = load_temp_pki();

        // Classical-only provider (X25519 only, no ML-KEM).
        #[allow(deprecated)]
        let mut classical_provider = rustls::crypto::ring::default_provider();
        classical_provider.kx_groups = vec![rustls::crypto::ring::kx_group::X25519];
        let classical_provider = Arc::new(classical_provider);

        // Case 1: PQC-required server rejects classical-only X25519 client.
        let pqc_srv_cfg = build_mtls_server_config_with_provider(
            &ca,
            &srv_cert,
            &srv_key,
            pqc_crypto_provider(true),
        )
        .expect("pqc server cfg");
        let classical_cli_cfg = build_mtls_client_config_with_provider(
            &ca,
            &cli_cert,
            &cli_key,
            classical_provider.clone(),
        )
        .expect("classical client cfg");

        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let acceptor = TlsAcceptor::from(pqc_srv_cfg);

        let srv_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept");
            acceptor.accept(tcp).await
        });

        let tcp = TcpStream::connect(addr).await.expect("connect");
        let connector = TlsConnector::from(classical_cli_cfg);
        let server_name = ServerName::try_from("localhost").expect("server_name");
        let cli_res = connector.connect(server_name, tcp).await;
        let srv_res = srv_task.await.expect("join");
        assert!(
            cli_res.is_err() && srv_res.is_err(),
            "PQC-required server must reject classical-only X25519 client"
        );

        // Case 2: PQC-required client rejects classical-only X25519 server.
        let classical_srv_cfg = build_mtls_server_config_with_provider(
            &ca,
            &srv_cert,
            &srv_key,
            classical_provider,
        )
        .expect("classical server cfg");
        let pqc_cli_cfg = build_mtls_client_config_with_provider(
            &ca,
            &cli_cert,
            &cli_key,
            pqc_crypto_provider(true),
        )
        .expect("pqc client cfg");

        let listener2 = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind2");
        let addr2 = listener2.local_addr().expect("local_addr2");
        let acceptor2 = TlsAcceptor::from(classical_srv_cfg);

        let srv_task2 = tokio::spawn(async move {
            let (tcp, _) = listener2.accept().await.expect("accept2");
            acceptor2.accept(tcp).await
        });

        let tcp2 = TcpStream::connect(addr2).await.expect("connect2");
        let connector2 = TlsConnector::from(pqc_cli_cfg);
        let server_name2 = ServerName::try_from("localhost").expect("server_name2");
        let cli_res2 = connector2.connect(server_name2, tcp2).await;
        let srv_res2 = srv_task2.await.expect("join2");
        assert!(
            cli_res2.is_err() && srv_res2.is_err(),
            "PQC-required client must reject classical-only X25519 server"
        );
    }

    #[tokio::test]
    async fn live_interop_rust_and_node_openssl35_x25519mlkem768_bidirectional() {
        let (dir, ca, srv_cert, srv_key, cli_cert, cli_key) = load_temp_pki();
        let ca_path = dir.path().join("ca.crt");
        let srv_cert_path = dir.path().join("daemon.crt");
        let srv_key_path = dir.path().join("daemon.key");
        let cli_cert_path = dir.path().join("cli.crt");
        let cli_key_path = dir.path().join("cli.key");

        // --------------------------------------------------------------------
        // Direction 1: Node.js (OpenSSL 3.5.x) mTLS Server pinned to
        //              X25519MLKEM768 + TLS_AES_256_GCM_SHA384  <--  Rust Client
        // --------------------------------------------------------------------
        let node_server_script = r#"
const fs = require('fs');
const tls = require('tls');
const [caPath, certPath, keyPath] = process.argv.slice(1);
const server = tls.createServer({
  ca: fs.readFileSync(caPath),
  cert: fs.readFileSync(certPath),
  key: fs.readFileSync(keyPath),
  requestCert: true,
  rejectUnauthorized: true,
  minVersion: 'TLSv1.3',
  maxVersion: 'TLSv1.3',
  ecdhCurve: 'X25519MLKEM768',
  ciphers: 'TLS_AES_256_GCM_SHA384',
}, (socket) => {
  let received = '';
  socket.setEncoding('utf8');
  socket.on('data', (chunk) => {
    received += chunk;
    if (received.includes('\n')) {
      const info = {
        ok: true,
        authorized: socket.authorized,
        protocol: socket.getProtocol(),
        cipher: socket.getCipher(),
        ephemeral: socket.getEphemeralKeyInfo(),
        openssl: process.versions.openssl,
        received: received.trim(),
      };
      socket.end(JSON.stringify(info) + '\n', () => {
        server.close(() => process.exit(0));
      });
    }
  });
});
server.listen(0, '127.0.0.1', () => {
  process.stdout.write(`PORT=${server.address().port}\n`);
});
"#;

        let mut child = Command::new("node")
            .arg("-e")
            .arg(node_server_script)
            .arg(&ca_path)
            .arg(&srv_cert_path)
            .arg(&srv_key_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn node mTLS server");

        let mut stdout_reader = BufReader::new(child.stdout.take().expect("node stdout"));
        let mut port_line = String::new();
        tokio::time::timeout(
            Duration::from_secs(10),
            stdout_reader.read_line(&mut port_line),
        )
        .await
        .expect("timeout waiting for node server port")
        .expect("read node port line");

        let node_port: u16 = port_line
            .trim()
            .strip_prefix("PORT=")
            .expect("PORT= prefix")
            .parse()
            .expect("valid port");

        let cli_cfg =
            build_mtls_client_config(&ca, &cli_cert, &cli_key).expect("rust client config");
        let tcp = TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, node_port)))
            .await
            .expect("connect to node server");
        let connector = TlsConnector::from(cli_cfg);
        let server_name = ServerName::try_from("localhost").expect("localhost");
        let mut tls_stream = tokio::time::timeout(
            Duration::from_secs(10),
            connector.connect(server_name, tcp),
        )
        .await
        .expect("timeout during Rust->Node handshake")
        .expect("Rust->Node X25519MLKEM768 handshake failed");

        let rust_cli_kx = tls_stream
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .expect("rust client kx")
            .name();
        let rust_cli_suite = tls_stream
            .get_ref()
            .1
            .negotiated_cipher_suite()
            .expect("rust client suite")
            .suite();
        assert_eq!(rust_cli_kx, NamedGroup::X25519MLKEM768);
        assert_eq!(rust_cli_suite, CipherSuite::TLS13_AES_256_GCM_SHA384);

        tls_stream
            .write_all(b"hello-from-rust-pqc\n")
            .await
            .expect("write to node");
        tls_stream.flush().await.expect("flush");

        let mut resp_line = String::new();
        let mut tls_reader = BufReader::new(tls_stream);
        tokio::time::timeout(Duration::from_secs(10), tls_reader.read_line(&mut resp_line))
            .await
            .expect("timeout reading node reply")
            .expect("read node reply");

        let node_srv_info: serde_json::Value =
            serde_json::from_str(resp_line.trim()).expect("parse node server json");
        assert_eq!(node_srv_info["ok"], true);
        assert_eq!(node_srv_info["authorized"], true);
        assert_eq!(node_srv_info["protocol"], "TLSv1.3");
        assert_eq!(
            node_srv_info["cipher"]["standardName"],
            "TLS_AES_256_GCM_SHA384"
        );
        assert_eq!(node_srv_info["received"], "hello-from-rust-pqc");

        // Close our client TLS stream so Node's `server.close()` completes immediately.
        let mut tls_stream = tls_reader.into_inner();
        let _ = tls_stream.shutdown().await;
        drop(tls_stream);

        let srv_status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("timeout waiting node server exit")
            .expect("wait node server");
        assert!(srv_status.success(), "node server exited with {srv_status}");

        // --------------------------------------------------------------------
        // Direction 2: Rust mTLS Server  <--  Node.js (OpenSSL 3.5.x) Client
        //              pinned to X25519MLKEM768 + TLS_AES_256_GCM_SHA384
        // --------------------------------------------------------------------
        let srv_cfg =
            build_mtls_server_config(&ca, &srv_cert, &srv_key).expect("rust server config");
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind rust server");
        let rust_port = listener.local_addr().expect("rust local_addr").port();
        let acceptor = TlsAcceptor::from(srv_cfg);

        let rust_srv_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.expect("accept node client");
            let tls = acceptor
                .accept(tcp)
                .await
                .expect("Node->Rust X25519MLKEM768 handshake failed");
            let kx = tls
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .expect("rust server kx")
                .name();
            let suite = tls
                .get_ref()
                .1
                .negotiated_cipher_suite()
                .expect("rust server suite")
                .suite();
            let (r, mut w) = tokio::io::split(tls);
            let mut br = BufReader::new(r);
            let mut msg = String::new();
            br.read_line(&mut msg).await.expect("read from node client");
            assert_eq!(msg.trim(), "hello-from-node-pqc");
            w.write_all(b"pong-from-rust-pqc\n")
                .await
                .expect("write to node client");
            w.flush().await.expect("flush to node client");
            w.shutdown().await.expect("shutdown rust server tls");
            (kx, suite)
        });

        let node_client_script = r#"
const fs = require('fs');
const tls = require('tls');
const [portStr, caPath, certPath, keyPath] = process.argv.slice(1);
const socket = tls.connect({
  host: '127.0.0.1',
  port: Number(portStr),
  servername: 'localhost',
  ca: fs.readFileSync(caPath),
  cert: fs.readFileSync(certPath),
  key: fs.readFileSync(keyPath),
  rejectUnauthorized: true,
  minVersion: 'TLSv1.3',
  maxVersion: 'TLSv1.3',
  ecdhCurve: 'X25519MLKEM768',
  ciphers: 'TLS_AES_256_GCM_SHA384',
}, () => {
  socket.write('hello-from-node-pqc\n');
});
let reply = '';
socket.setEncoding('utf8');
socket.on('data', (chunk) => {
  reply += chunk;
});
socket.on('end', () => {
  const out = {
    ok: true,
    authorized: socket.authorized,
    protocol: socket.getProtocol(),
    cipher: socket.getCipher(),
    ephemeral: socket.getEphemeralKeyInfo(),
    openssl: process.versions.openssl,
    reply: reply.trim(),
  };
  process.stdout.write(JSON.stringify(out) + '\n');
});
socket.on('error', (err) => {
  console.error(err);
  process.exit(1);
});
"#;

        let output = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new("node")
                .arg("-e")
                .arg(node_client_script)
                .arg(rust_port.to_string())
                .arg(&ca_path)
                .arg(&cli_cert_path)
                .arg(&cli_key_path)
                .output(),
        )
        .await
        .expect("timeout waiting for node client")
        .expect("run node client");

        assert!(
            output.status.success(),
            "node client failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let node_cli_info: serde_json::Value = serde_json::from_slice(&output.stdout)
            .expect("parse node client stdout json");
        assert_eq!(node_cli_info["ok"], true);
        assert_eq!(node_cli_info["authorized"], true);
        assert_eq!(node_cli_info["protocol"], "TLSv1.3");
        assert_eq!(
            node_cli_info["cipher"]["standardName"],
            "TLS_AES_256_GCM_SHA384"
        );
        assert_eq!(node_cli_info["reply"], "pong-from-rust-pqc");

        let (rust_srv_kx, rust_srv_suite) =
            tokio::time::timeout(Duration::from_secs(10), rust_srv_task)
                .await
                .expect("timeout waiting for rust server task")
                .expect("rust server task panicked");
        assert_eq!(rust_srv_kx, NamedGroup::X25519MLKEM768);
        assert_eq!(rust_srv_suite, CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    #[test]
    fn pqc_required_env_parser_accepts_on_and_standard_truthy_values() {
        for truthy in ["1", "true", "TRUE", "True", "yes", "YES", "on", "ON", " On "] {
            assert!(
                parse_pqc_required_value(truthy),
                "expected {truthy:?} to enable LATTICE_PQC_REQUIRED"
            );
        }
        for falsy in ["", " ", "0", "false", "no", "off", "enabled", "2"] {
            assert!(
                !parse_pqc_required_value(falsy),
                "expected {falsy:?} to NOT enable LATTICE_PQC_REQUIRED"
            );
        }
    }
}
