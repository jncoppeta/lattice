//! Pure-Rust Tailscale DERP v2 HTTPS Relay Client, Public/Private DERP Map Cache,
//! and SSRF / DNS-Pinning Guard.
//!
//! Supports BOTH:
//! - **Public Tailscale/Tailcat DERP relays** (`https://tailcat.dev/derpmap.json`, ETag + 1h disk cache)
//! - **Self-hosted private DERP servers** (`DerpConfig` with custom hostname/IP/ports/optional CA PEM)
//!
//! Wire-compatible with Tailscale's DERP v2 binary protocol (`Upgrade: DERP`, `DERP🔑` 8-byte
//! magic, NaCl `crypto_box` `ClientInfo`/`ServerInfo`, `SendPacket`, `RecvPacket`, `KeepAlive`,
//! `NotePreferred`, `PeerGone`, `Ping`/`Pong`).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::cbor_wire::{WireConnInfo, WireNode, WireRegion, x25519_public};
use crate::nacl_box::{box_open, try_box_seal};
use crate::peers::{DerpConfig, DerpMode, PrivateDerpServer, is_unconditionally_blocked_derp_ip};

pub const DEFAULT_DERP_MAP_URL: &str = "https://tailcat.dev/derpmap.json";
const DERP_MAP_CACHE_MAX_AGE_SECS: u64 = 3600;
const MAX_DERP_MAP_BYTES: usize = 8 * 1024 * 1024;
const MAX_DERP_FRAME_BYTES: usize = 256 * 1024;

// Tailscale DERP v2 binary frame types
pub const FRAME_SERVER_KEY: u8 = 0x01;
pub const FRAME_CLIENT_INFO: u8 = 0x02;
pub const FRAME_SERVER_INFO: u8 = 0x03;
pub const FRAME_SEND_PACKET: u8 = 0x04;
pub const FRAME_RECV_PACKET: u8 = 0x05;
pub const FRAME_KEEP_ALIVE: u8 = 0x06;
pub const FRAME_NOTE_PREFERRED: u8 = 0x07;
pub const FRAME_PEER_GONE: u8 = 0x08;
pub const FRAME_PING: u8 = 0x12;
pub const FRAME_PONG: u8 = 0x13;

/// Tailscale DERP server magic: `"DERP🔑"` (`44 45 52 50 f0 9f 94 91`).
pub const DERP_MAGIC: [u8; 8] = [0x44, 0x45, 0x52, 0x50, 0xf0, 0x9f, 0x94, 0x91];

// ── SSRF & DNS-Pinning Guards (Full Parity with Go main.go / main_test.go) ──

/// Returns `true` if `ip` is NOT a globally routable public unicast IP (blocks RFC1918,
/// loopback, 0.0.0.0/8, CGNAT 100.64.0.0/10, 192.0.0.0/24, 198.18.0.0/15, 240.0.0.0/4,
/// link-local, multicast, IPv4-compat ::/96, NAT64 64:ff9b::/96 & 64:ff9b:1::/48, SIIT,
/// 6to4, Teredo, site-local fec0::/10, discard 100::/64, AWS IPv6 IMDS fd00:ec2::/32).
pub fn is_blocked_derp_ip_addr(ip: IpAddr) -> bool {
    if is_unconditionally_blocked_derp_ip(ip) {
        return true;
    }
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if o[0] == 100 && (o[1] & 0xc0) == 64 {
                return true; // CGNAT / Alibaba IMDS
            }
            if o[0] == 192 && o[1] == 0 && o[2] == 0 {
                return true;
            }
            if o[0] == 198 && (o[1] & 0xfe) == 18 {
                return true;
            }
            if o[0] >= 240 {
                return true;
            }
            v4.is_private()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_derp_ip_addr(IpAddr::V4(v4));
            }
            let s = v6.octets();
            // ::/96 IPv4-compatible
            if s[..12].iter().all(|&b| b == 0) {
                return true;
            }
            // NAT64 64:ff9b::/96 and 64:ff9b:1::/48
            if s[0] == 0x00 && s[1] == 0x64 && s[2] == 0xff && s[3] == 0x9b
                && (s[4..12].iter().all(|&b| b == 0) || (s[4] == 0x00 && s[5] == 0x01))
            {
                return true;
            }
            // SIIT ::ffff:0:0:0/96
            if s[..8].iter().all(|&b| b == 0) && s[8] == 0xff && s[9] == 0xff && s[10] == 0 && s[11] == 0 {
                return true;
            }
            // 6to4 2002::/16 & Teredo 2001::/32
            if (s[0] == 0x20 && s[1] == 0x02)
                || (s[0] == 0x20 && s[1] == 0x01 && s[2] == 0x00 && s[3] == 0x00)
            {
                return true;
            }
            // Site-local fec0::/10, discard 100::/64, ULA fc00::/7
            if (s[0] == 0xfe && (s[1] & 0xc0) == 0xc0)
                || (s[0] == 0x01 && s[1] == 0x00 && s[2..8].iter().all(|&b| b == 0))
                || (s[0] & 0xfe) == 0xfc
            {
                return true;
            }
            false
        }
    }
}

pub fn is_blocked_derp_hostname(host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    h.is_empty()
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h == "metadata.google.internal"
        || h.contains('%')
}

fn is_approved_private_derp_host(host: &str, cfg: &DerpConfig) -> Option<PrivateDerpServer> {
    if cfg.mode == DerpMode::Public || cfg.mode == DerpMode::Off {
        return None;
    }
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    cfg.servers
        .iter()
        .find(|s| {
            let host_match = s.hostname.as_deref().is_some_and(|h| {
                h.trim()
                    .trim_end_matches('.')
                    .eq_ignore_ascii_case(&clean)
            });
            host_match
                || s.ipv4
                    .as_deref()
                    .is_some_and(|ip| ip.eq_ignore_ascii_case(&clean))
                || s.ipv6
                    .as_deref()
                    .is_some_and(|ip| ip.eq_ignore_ascii_case(&clean))
        })
        .cloned()
}

#[cfg(test)]
pub fn allow_insecure_tests_env() -> bool {
    false
}

#[cfg(not(test))]
pub fn allow_insecure_tests_env() -> bool {
    false
}

/// Resolves a DERP host to validated IP addresses (blocking private/loopback/IMDS/zone-ID IPs
/// unless `approved_private` permits RFC1918 while still unconditionally blocking loopback/IMDS).
pub fn resolve_and_validate_derp_host(
    host: &str,
    port: u16,
    cfg: &DerpConfig,
) -> Result<Vec<SocketAddr>, String> {
    if allow_insecure_tests_env() {
        let addrs: Vec<SocketAddr> = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {host}:{port}: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("no addresses resolved for {host}:{port}"));
        }
        return Ok(addrs);
    }
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if clean.contains('%') || is_blocked_derp_hostname(clean) {
        return Err(format!("DERP host '{host}' is blocked"));
    }
    let approved_private = is_approved_private_derp_host(clean, cfg);
    let allow_rfc1918 = approved_private.as_ref().is_some_and(|s| s.allow_private_ip);
    if let Ok(ip) = clean.parse::<IpAddr>() {
        if allow_rfc1918 {
            if is_unconditionally_blocked_derp_ip(ip) {
                return Err(format!("private DERP IP '{ip}' is unconditionally blocked"));
            }
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        if is_blocked_derp_ip_addr(ip) {
            return Err(format!("DERP IP '{ip}' is blocked (private/loopback/reserved)"));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let resolved: Vec<SocketAddr> = (clean, port)
        .to_socket_addrs()
        .map_err(|e| format!("DERP host '{host}' DNS lookup failed: {e}"))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("DERP host '{host}' resolved to zero addresses"));
    }
    for sa in &resolved {
        if allow_rfc1918 {
            if is_unconditionally_blocked_derp_ip(sa.ip()) {
                return Err(format!(
                    "private DERP host '{host}' resolved to unconditionally blocked address {}",
                    sa.ip()
                ));
            }
        } else if is_blocked_derp_ip_addr(sa.ip()) {
            return Err(format!(
                "DERP host '{host}' resolved to blocked address {}",
                sa.ip()
            ));
        }
    }
    Ok(resolved)
}

/// Validates an untrusted `tc...` dial address against PSK, MITM (`InsecureForTests`),
/// DERP policy mode (`public`/`private`/`hybrid`/`off`), and SSRF rules.
pub fn validate_dial_addr(addr: &str, derp_cfg: &DerpConfig) -> Result<WireConnInfo, String> {
    let ci = WireConnInfo::parse_addr(addr)?;
    if ci.server_disco_public.is_none()
        || ci.server_disco_public.is_some_and(|k| k.iter().all(|&b| b == 0))
    {
        return Err("tailcat address missing disco public key".to_string());
    }
    if ci.hybrid {
        return Err(
            "tailcat address uses experimental Go-only hybrid ML-KEM WireGuard flag; Lattice uses standard Noise_IKpsk2 256-bit PSK + X25519MLKEM768 inner mTLS"
                .to_string(),
        );
    }
    if !ci.has_nonzero_psk() {
        return Err("tailcat address missing non-zero 256-bit WireGuard preshared key".to_string());
    }
    if let Some(psk_bytes) = ci.psk_32() {
        let psk_str = crate::cbor_wire::format_psk(&psk_bytes);
        crate::validate_preshared_key(&psk_str)?;
        if lattice_core::constant_time_eq(&psk_bytes, &ci.server_public) {
            return Err(
                "tailcat address rejected: WireGuard preshared key must be distinct from server public key"
                    .to_string(),
            );
        }
    }
    if derp_cfg.mode == DerpMode::Off {
        return Err("DERP relays are disabled (derp.mode=off)".to_string());
    }
    if allow_insecure_tests_env() {
        return Ok(ci);
    }
    for reg in &ci.regions {
        for node in &reg.nodes {
            if node.insecure_for_tests {
                return Err(
                    "tailcat address rejected: embedded DERP node disables TLS verification"
                        .to_string(),
                );
            }
            if !node.cert_name.is_empty() && is_blocked_derp_hostname(&node.cert_name) {
                return Err(format!(
                    "tailcat address rejected: blocked DERP cert_name '{}'",
                    node.cert_name
                ));
            }
            let approved = is_approved_private_derp_host(&node.host_name, derp_cfg);
            let allow_rfc1918 = approved.as_ref().is_some_and(|s| s.allow_private_ip);
            if derp_cfg.mode == DerpMode::Private && approved.is_none() {
                return Err(format!(
                    "tailcat address rejected: DERP host '{}' is not in local private DERP allowlist (derp.mode=private)",
                    node.host_name
                ));
            }
            // Anti-auth-key-exfiltration: when an embedded node matches a local approved private
            // DERP server, reject any split-brain cert_name / IP / port override that could trick
            // the client into sending private auth_key to an attacker host!
            if let Some(ref srv) = approved {
                if !node.cert_name.is_empty() {
                    let expected_host = srv
                        .hostname
                        .as_deref()
                        .or(srv.ipv4.as_deref())
                        .or(srv.ipv6.as_deref())
                        .unwrap_or("");
                    if !node.cert_name.eq_ignore_ascii_case(expected_host) {
                        return Err(format!(
                            "tailcat address rejected: DERP cert_name '{}' does not match configured private DERP host '{expected_host}'",
                            node.cert_name
                        ));
                    }
                }
                if node.derp_port > 0 && node.derp_port != srv.derp_port as i64 {
                    return Err(format!(
                        "tailcat address rejected: DERP port {} does not match configured private DERP port {}",
                        node.derp_port, srv.derp_port
                    ));
                }
                if let Some(ref pinned_v4) = srv.ipv4
                    && !node.ipv4.is_empty()
                    && !node.ipv4.eq_ignore_ascii_case("none")
                    && !node.ipv4.eq_ignore_ascii_case(pinned_v4)
                {
                    return Err(format!(
                        "tailcat address rejected: DERP IPv4 '{}' does not match configured private DERP IPv4 '{pinned_v4}'",
                        node.ipv4
                    ));
                }
                if let Some(ref pinned_v6) = srv.ipv6
                    && !node.ipv6.is_empty()
                    && !node.ipv6.eq_ignore_ascii_case("none")
                    && !node.ipv6.eq_ignore_ascii_case(pinned_v6)
                {
                    return Err(format!(
                        "tailcat address rejected: DERP IPv6 '{}' does not match configured private DERP IPv6 '{pinned_v6}'",
                        node.ipv6
                    ));
                }
            }
            for raw_ip in [&node.ipv4, &node.ipv6] {
                let s = raw_ip.trim().trim_matches(|c| c == '[' || c == ']');
                if s.is_empty() || s.eq_ignore_ascii_case("none") {
                    continue;
                }
                if s.contains('%') {
                    return Err("tailcat address rejected: embedded DERP IP contains zone ID".to_string());
                }
                let ip: IpAddr = s
                    .parse()
                    .map_err(|_| format!("tailcat address rejected: invalid embedded DERP IP '{raw_ip}'"))?;
                if allow_rfc1918 {
                    if is_unconditionally_blocked_derp_ip(ip) {
                        return Err(format!(
                            "tailcat address rejected: private DERP node IP '{ip}' is unconditionally blocked"
                        ));
                    }
                } else if is_blocked_derp_ip_addr(ip) {
                    return Err(format!(
                        "tailcat address rejected: embedded DERP node targets blocked IP '{ip}'"
                    ));
                }
            }
            if approved.is_none() {
                if is_blocked_derp_hostname(&node.host_name) {
                    return Err(format!(
                        "tailcat address rejected: blocked DERP hostname '{}'",
                        node.host_name
                    ));
                }
                if let Ok(ip) = node.host_name.trim().trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>()
                    && is_blocked_derp_ip_addr(ip)
                {
                    return Err("tailcat address rejected: embedded DERP hostname is blocked IP".to_string());
                }
            }
        }
    }
    Ok(ci)
}

// ── Public & Private DERP Map Fetching + Disk Cache ─────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerpMapJson {
    #[serde(rename = "Regions", default)]
    pub regions: HashMap<String, DerpRegionJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerpRegionJson {
    #[serde(rename = "RegionID")]
    pub region_id: i64,
    #[serde(rename = "RegionCode", default)]
    pub region_code: String,
    #[serde(rename = "RegionName", default)]
    pub region_name: String,
    #[serde(rename = "Nodes", default)]
    pub nodes: Vec<DerpNodeJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DerpNodeJson {
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "RegionID", default)]
    pub region_id: i64,
    #[serde(rename = "HostName", default)]
    pub host_name: String,
    #[serde(rename = "CertName", default)]
    pub cert_name: String,
    #[serde(rename = "IPv4", default)]
    pub ipv4: String,
    #[serde(rename = "IPv6", default)]
    pub ipv6: String,
    #[serde(rename = "STUNPort", default)]
    pub stun_port: i64,
    #[serde(rename = "DERPPort", default)]
    pub derp_port: i64,
    #[serde(rename = "STUNOnly", default)]
    pub stun_only: bool,
    #[serde(rename = "InsecureForTests", default)]
    pub insecure_for_tests: bool,
}

impl DerpRegionJson {
    pub fn to_wire_region(&self) -> WireRegion {
        WireRegion {
            region_id: self.region_id,
            region_code: self.region_code.clone(),
            region_name: self.region_name.clone(),
            nodes: self
                .nodes
                .iter()
                .filter(|n| !n.stun_only)
                .map(|n| WireNode {
                    name: n.name.clone(),
                    region_id: if n.region_id != 0 { n.region_id } else { self.region_id },
                    host_name: n.host_name.clone(),
                    cert_name: n.cert_name.clone(),
                    ipv4: n.ipv4.clone(),
                    ipv6: n.ipv6.clone(),
                    stun_port: n.stun_port,
                    derp_port: n.derp_port,
                    insecure_for_tests: n.insecure_for_tests,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskDerpCacheEntry {
    data: String,
    etag: Option<String>,
    stored_at_secs: u64,
}

fn default_derp_cache_path() -> PathBuf {
    lattice_core::platform::cache_dir()
        .join("lattice")
        .join("tailcat")
        .join("derpmap-cache.json")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_non_symlink_pem_file(path_str: &str) -> Result<String, String> {
    let path = Path::new(path_str);
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat PEM '{}': {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlinked PEM '{}'", path.display()));
    }
    if !meta.file_type().is_file() || meta.len() > 256 * 1024 {
        return Err(format!("invalid PEM file '{}'", path.display()));
    }
    std::fs::read_to_string(path).map_err(|e| format!("read PEM '{}': {e}", path.display()))
}

fn load_private_client_mtls(srv: &PrivateDerpServer) -> Result<Option<(String, String)>, String> {
    match (
        srv.client_cert_path.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        srv.client_key_path.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(cp), Some(kp)) => {
            let cert = read_non_symlink_pem_file(cp)?;
            let key = read_non_symlink_pem_file(kp)?;
            Ok(Some((cert, key)))
        }
        (None, None) => Ok(None),
        _ => Err("private DERP client_cert_path and client_key_path must both be set".to_string()),
    }
}

fn build_webpki_tls_config(
    extra_ca_pem: Option<&str>,
    client_mtls: Option<(&str, &str)>,
) -> Result<Arc<rustls::ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(pem) = extra_ca_pem
        && !pem.trim().is_empty()
    {
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            let c = cert.map_err(|e| format!("parse private DERP CA PEM: {e}"))?;
            roots
                .add(c)
                .map_err(|e| format!("add private DERP CA cert: {e}"))?;
        }
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("configure TLS protocol versions: {e}"))?
        .with_root_certificates(roots);
    let cfg = if let Some((cert_pem, key_pem)) = client_mtls {
        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("parse private DERP client cert PEM: {e}"))?;
        let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
            .map_err(|e| format!("parse private DERP client key PEM: {e}"))?;
        builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| format!("configure private DERP client mTLS cert: {e}"))?
    } else {
        builder.with_no_client_auth()
    };
    Ok(Arc::new(cfg))
}

/// Fetches a DERP map from `url` (public `https://tailcat.dev/derpmap.json` or a private
/// self-hosted HTTPS DERP map URL) with 1h disk cache, ETag `If-None-Match` revalidation,
/// DNS-pinned SSRF guard, optional custom CA PEM / leaf SHA-256 pin, and stale-cache fallback.
pub async fn fetch_public_derp_map(
    url: &str,
    mode_header: &str,
    derp_cfg: &DerpConfig,
) -> Result<DerpMapJson, String> {
    // Public DERP map fetch NEVER sends private auth headers or client mTLS certs!
    fetch_derp_map_with_tls(url, mode_header, derp_cfg, None, None, None, None).await
}

pub async fn fetch_derp_map_with_tls(
    url: &str,
    mode_header: &str,
    derp_cfg: &DerpConfig,
    extra_ca_pem: Option<&str>,
    cert_sha256_pin: Option<&str>,
    auth_header: Option<(&str, &str)>,
    client_mtls: Option<(&str, &str)>,
) -> Result<DerpMapJson, String> {
    let cache_path = default_derp_cache_path();
    let mut cache_map: HashMap<String, DiskDerpCacheEntry> = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut cached_data: Option<String> = None;
    let mut cached_etag: Option<String> = None;
    // Do not serve unauthenticated disk cache when an explicit private auth_header is present.
    if auth_header.is_none()
        && let Some(entry) = cache_map.get(url)
        && let Ok(parsed) = serde_json::from_str::<DerpMapJson>(&entry.data)
    {
        if now_secs().saturating_sub(entry.stored_at_secs) < DERP_MAP_CACHE_MAX_AGE_SECS {
            return Ok(parsed);
        }
        cached_data = Some(entry.data.clone());
        cached_etag = entry.etag.clone();
    }

    let fetch_res = https_get_derp_map(
        url,
        mode_header,
        cached_etag.as_deref(),
        derp_cfg,
        extra_ca_pem,
        cert_sha256_pin,
        auth_header,
        client_mtls,
    )
    .await;
    match fetch_res {
        Ok((304, _, _)) => {
            if let Some(ref data) = cached_data
                && let Ok(parsed) = serde_json::from_str::<DerpMapJson>(data)
            {
                cache_map.insert(
                    url.to_string(),
                    DiskDerpCacheEntry {
                        data: data.clone(),
                        etag: cached_etag,
                        stored_at_secs: now_secs(),
                    },
                );
                save_derp_cache(&cache_path, &cache_map);
                return Ok(parsed);
            }
            Err("DERP map returned 304 without valid cached body".to_string())
        }
        Ok((200, body, etag)) => {
            let parsed: DerpMapJson = serde_json::from_str(&body)
                .map_err(|e| format!("invalid DERP map JSON from {url}: {e}"))?;
            if auth_header.is_none() {
                cache_map.insert(
                    url.to_string(),
                    DiskDerpCacheEntry {
                        data: body,
                        etag,
                        stored_at_secs: now_secs(),
                    },
                );
                save_derp_cache(&cache_path, &cache_map);
            }
            Ok(parsed)
        }
        Ok((code @ (401 | 403), _, _)) => Err(format!(
            "DERP server rejected access key (HTTP {code}) — check --derp-key / Access key"
        )),
        Ok((code, _, _)) => {
            if let Some(ref data) = cached_data
                && let Ok(parsed) = serde_json::from_str::<DerpMapJson>(data)
            {
                return Ok(parsed);
            }
            Err(format!("DERP map fetch {url} failed with HTTP {code}"))
        }
        Err(e) => {
            if let Some(ref data) = cached_data
                && let Ok(parsed) = serde_json::from_str::<DerpMapJson>(data)
            {
                return Ok(parsed);
            }
            Err(e)
        }
    }
}

fn save_derp_cache(path: &Path, map: &HashMap<String, DiskDerpCacheEntry>) {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = lattice_core::platform::ensure_private_dir(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(map) {
        let _ = lattice_core::platform::write_private_atomic(path, &bytes);
    }
}

#[allow(clippy::too_many_arguments)]
async fn https_get_derp_map(
    url: &str,
    mode_header: &str,
    etag: Option<&str>,
    derp_cfg: &DerpConfig,
    extra_ca_pem: Option<&str>,
    cert_sha256_pin: Option<&str>,
    auth_header: Option<(&str, &str)>,
    client_mtls: Option<(&str, &str)>,
) -> Result<(u16, String, Option<String>), String> {
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("DERP map URL must use https://: {url}"))?;
    let (host_port, path) = rest
        .split_once('/')
        .map(|(h, p)| (h, format!("/{p}")))
        .unwrap_or((rest, "/".to_string()));
    let (host, port) = host_port
        .rsplit_once(':')
        .and_then(|(h, p)| p.parse::<u16>().ok().map(|pn| (h, pn)))
        .unwrap_or((host_port, 443));

    let addrs = resolve_and_validate_derp_host(host, port, derp_cfg)?;
    let tcp = connect_tcp_direct_or_proxy(host, port, &addrs)
        .await
        .map_err(|e| format!("failed to connect to DERP map host {host}:{port}: {e}"))?;
    let tls_cfg = build_webpki_tls_config(extra_ca_pem, client_mtls)?;
    let server_name =
        ServerName::try_from(host.to_string()).map_err(|_| format!("invalid TLS host {host}"))?;
    let mut tls = tokio::time::timeout(
        Duration::from_secs(8),
        TlsConnector::from(tls_cfg).connect(server_name, tcp),
    )
    .await
    .map_err(|_| format!("TLS timeout fetching {url}"))?
    .map_err(|e| format!("TLS error fetching {url}: {e}"))?;

    if let Some(expected_pin) = cert_sha256_pin.filter(|p| !p.trim().is_empty()) {
        let (_, conn) = tls.get_ref();
        let leaf = conn
            .peer_certificates()
            .and_then(|cs| cs.first())
            .ok_or_else(|| "DERP map server presented no TLS leaf certificate".to_string())?;
        let actual_fp = lattice_core::sha256_hex(leaf.as_ref());
        if !lattice_core::constant_time_eq(
            actual_fp.as_bytes(),
            expected_pin.trim().to_ascii_lowercase().as_bytes(),
        ) {
            return Err(format!(
                "DERP map TLS certificate pin mismatch for {host}: got {actual_fp}, expected {expected_pin}"
            ));
        }
    }

    if mode_header.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid Tailcat-Mode header".to_string());
    }
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: lattice-tailcat-rs/1\r\nTailcat-Mode: {mode_header}\r\nConnection: close\r\n"
    );
    if let Some((hdr_name, hdr_val)) = auth_header {
        req.push_str(&format!("{hdr_name}: {hdr_val}\r\n"));
    }
    if let Some(et) = etag
        && !et.bytes().any(|b| b < 0x20 || b == 0x7f)
        && et.len() <= 256
    {
        req.push_str(&format!("If-None-Match: {et}\r\n"));
    }
    req.push_str("\r\n");
    tls.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("write DERP map request: {e}"))?;
    tls.flush().await.ok();

    let mut raw = Vec::new();
    let mut limited = tls.take(MAX_DERP_MAP_BYTES as u64);
    tokio::time::timeout(Duration::from_secs(10), limited.read_to_end(&mut raw))
        .await
        .map_err(|_| format!("timeout reading {url}"))?
        .map_err(|e| format!("read {url}: {e}"))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from DERP map server".to_string())?;
    if split > 16 * 1024 {
        return Err("DERP map HTTP response headers exceed 16 KiB cap".to_string());
    }
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let resp_etag = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        let trimmed = v.trim();
        (k.trim().eq_ignore_ascii_case("etag")
            && trimmed.len() <= 256
            && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f))
        .then(|| trimmed.to_string())
    });
    let is_chunked = head.lines().any(|l| {
        let lower = l.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    let body_bytes = if is_chunked {
        decode_chunked_simple(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body_bytes).into_owned(), resp_etag))
}

fn decode_chunked_simple(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let Some(rel) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let sz = String::from_utf8_lossy(&raw[i..i + rel]);
        let Ok(len) = usize::from_str_radix(sz.split(';').next().unwrap_or("").trim(), 16) else {
            break;
        };
        i += rel + 2;
        if len == 0 {
            break;
        }
        let end = i.saturating_add(len).min(raw.len());
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
    }
    out
}

/// Converts a configured `PrivateDerpServer` into a `WireRegion`.
pub fn private_server_to_wire_region(srv: &PrivateDerpServer) -> WireRegion {
    let region_id = if srv.region_id > 0 {
        srv.region_id as i64
    } else {
        901
    };
    let host_name = srv
        .hostname
        .clone()
        .or_else(|| srv.ipv4.clone())
        .or_else(|| srv.ipv6.clone())
        .unwrap_or_else(|| srv.id.clone());
    WireRegion {
        region_id,
        region_code: srv.id.clone(),
        region_name: srv.name.clone(),
        nodes: vec![WireNode {
            name: format!("{region_id}a"),
            region_id,
            host_name,
            cert_name: String::new(),
            ipv4: srv.ipv4.clone().unwrap_or_default(),
            ipv6: srv.ipv6.clone().unwrap_or_default(),
            stun_port: srv.stun_port as i64,
            derp_port: srv.derp_port as i64,
            insecure_for_tests: false,
        }],
    }
}

/// Selects the lowest-latency DERP region for a server according to `DerpConfig`
/// (`Public` / `Private` / `Hybrid` / `Off`).
pub async fn select_server_derp_region(derp_cfg: &DerpConfig) -> Result<WireRegion, String> {
    match derp_cfg.mode {
        DerpMode::Off => Err("DERP relays are disabled (derp.mode=off)".to_string()),
        DerpMode::Private => {
            let srv = derp_cfg.active_private_server().ok_or_else(|| {
                "derp.mode=private requires at least one configured private DERP server (`lattice tailcat derp add ...`)"
                    .to_string()
            })?;
            if let Some(ref url) = srv.derp_map_url
                && !url.trim().is_empty()
            {
                let private_ca = srv.ca_pem_path.as_deref().and_then(|p| {
                    read_non_symlink_pem_file(p).ok()
                });
                let auth_hdr = srv.formatted_auth_header();
                let client_mtls = load_private_client_mtls(srv)?;
                let map = fetch_derp_map_with_tls(
                    url.trim(),
                    "server",
                    derp_cfg,
                    private_ca.as_deref(),
                    srv.cert_sha256.as_deref(),
                    auth_hdr.as_ref().map(|(k, v)| (k.as_str(), v.as_str())),
                    client_mtls.as_ref().map(|(c, k)| (c.as_str(), k.as_str())),
                )
                .await?;
                if let Some(r) = map
                    .regions
                    .values()
                    .map(DerpRegionJson::to_wire_region)
                    .find(|r| !r.nodes.is_empty())
                {
                    return Ok(r);
                }
            }
            Ok(private_server_to_wire_region(srv))
        }
        DerpMode::Hybrid => {
            if let Some(srv) = derp_cfg.active_private_server() {
                return Ok(private_server_to_wire_region(srv));
            }
            pick_best_public_region(derp_cfg).await
        }
        DerpMode::Public => pick_best_public_region(derp_cfg).await,
    }
}

async fn pick_best_public_region(derp_cfg: &DerpConfig) -> Result<WireRegion, String> {
    let url = std::env::var("LATTICE_TAILCAT_DERP_MAP_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DERP_MAP_URL.to_string());
    let map = fetch_public_derp_map(&url, "server", derp_cfg).await?;
    let mut regions: Vec<WireRegion> = map
        .regions
        .values()
        .map(DerpRegionJson::to_wire_region)
        .filter(|r| !r.nodes.is_empty())
        .collect();
    if regions.is_empty() {
        return Err("public DERP map contains no usable relay regions".to_string());
    }
    if let Ok(raw_rid) = std::env::var("LATTICE_TAILCAT_DERP_REGION")
        && !raw_rid.trim().is_empty()
    {
        let want: i64 = raw_rid
            .trim()
            .parse()
            .map_err(|_| format!("invalid LATTICE_TAILCAT_DERP_REGION '{raw_rid}'"))?;
        return regions
            .into_iter()
            .find(|r| r.region_id == want)
            .ok_or_else(|| format!("requested DERP region ID {want} not found in {url}"));
    }
    regions.sort_by_key(|r| r.region_id);

    // Parallel latency probe across regions (capped at 2s)
    let mut set = tokio::task::JoinSet::new();
    for reg in regions.iter().cloned().take(24) {
        let cfg_c = derp_cfg.clone();
        set.spawn(async move {
            let node = &reg.nodes[0];
            let port = if node.derp_port > 0 { node.derp_port as u16 } else { 443 };
            let target = if !node.ipv4.is_empty() && !node.ipv4.eq_ignore_ascii_case("none") {
                node.ipv4.as_str()
            } else {
                node.host_name.as_str()
            };
            let Ok(addrs) = resolve_and_validate_derp_host(target, port, &cfg_c) else {
                return None;
            };
            let t0 = Instant::now();
            match tokio::time::timeout(Duration::from_millis(1500), TcpStream::connect(addrs[0])).await {
                Ok(Ok(_)) => Some((t0.elapsed(), reg)),
                _ => None,
            }
        });
    }
    let mut best: Option<(Duration, WireRegion)> = None;
    while let Some(res) = set.join_next().await {
        if let Ok(Some((lat, reg))) = res
            && best.as_ref().is_none_or(|(b, _)| lat < *b)
        {
            best = Some((lat, reg));
        }
    }
    Ok(best.map(|(_, r)| r).unwrap_or_else(|| regions.remove(0)))
}

// ── HTTPS_PROXY (HTTP CONNECT) & NO_PROXY Support (`useproxy.go` parity) ────

#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpProxyConfig {
    host: String,
    port: u16,
    basic_auth_b64: Option<String>,
}

fn base64_std_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn host_matches_no_proxy(target_host: &str, no_proxy_raw: &str) -> bool {
    let host = target_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    for entry in no_proxy_raw.split(',') {
        let e = entry.trim().to_ascii_lowercase();
        if e.is_empty() {
            continue;
        }
        if e == "*" {
            return true;
        }
        let pattern = e.trim_start_matches('.');
        if host == pattern || host.ends_with(&format!(".{pattern}")) {
            return true;
        }
    }
    false
}

fn parse_http_proxy_url(raw: &str) -> Option<HttpProxyConfig> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\r', '\n']) {
        return None;
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("HTTP://"))
        .or_else(|| (!trimmed.contains("://")).then_some(trimmed))?;
    let authority = rest.split('/').next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let (auth_part, host_port) = match authority.rsplit_once('@') {
        Some((u, hp)) => (Some(u), hp),
        None => (None, authority),
    };
    let (host, port) = if let Some(after_lbracket) = host_port.strip_prefix('[') {
        let (h, tail) = after_lbracket.split_once(']')?;
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(8080);
        (h.to_string(), p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let p = p_str.parse::<u16>().ok()?;
        (h.to_string(), p)
    } else {
        (host_port.to_string(), 8080)
    };
    if host.is_empty() || host.contains(['\r', '\n', ' ']) {
        return None;
    }
    let basic_auth_b64 = auth_part
        .filter(|a| !a.is_empty() && !a.contains(['\r', '\n']))
        .map(|a| base64_std_encode(a.as_bytes()));
    Some(HttpProxyConfig {
        host,
        port,
        basic_auth_b64,
    })
}

fn https_proxy_for_host(target_host: &str) -> Option<HttpProxyConfig> {
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if !no_proxy.is_empty() && host_matches_no_proxy(target_host, &no_proxy) {
        return None;
    }
    let raw = std::env::var("HTTPS_PROXY")
        .or_else(|_| std::env::var("https_proxy"))
        .ok()?;
    parse_http_proxy_url(&raw)
}

async fn connect_via_http_proxy(
    proxy: &HttpProxyConfig,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    if target_host.contains(['\r', '\n', ' ']) {
        return Err("invalid target host for HTTP CONNECT".to_string());
    }
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut tcp = tokio::time::timeout(
        Duration::from_secs(6),
        TcpStream::connect((proxy.host.as_str(), proxy.port)),
    )
    .await
    .map_err(|_| format!("timeout connecting to HTTPS_PROXY {}:{}", proxy.host, proxy.port))?
    .map_err(|e| format!("HTTPS_PROXY connect {}:{}: {e}", proxy.host, proxy.port))?;
    let _ = tcp.set_nodelay(true);

    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: lattice-tailcat-rs/1\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(ref b64) = proxy.basic_auth_b64 {
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    tcp.write_all(req.as_bytes())
        .await
        .map_err(|e| format!("HTTPS_PROXY CONNECT write: {e}"))?;
    tcp.flush().await.ok();

    let mut hdr = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            tcp.read_exact(&mut b)
                .await
                .map_err(|e| format!("HTTPS_PROXY CONNECT read: {e}"))?;
            hdr.push(b[0]);
            if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                break;
            }
            if hdr.len() > 8192 {
                return Err("HTTPS_PROXY response header too large".to_string());
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "HTTPS_PROXY CONNECT timed out".to_string())??;

    let head = String::from_utf8_lossy(&hdr);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!(
            "HTTPS_PROXY rejected CONNECT {authority} with HTTP {status}"
        ));
    }
    Ok(tcp)
}

async fn connect_tcp_direct_or_proxy(
    target_host: &str,
    target_port: u16,
    validated_addrs: &[SocketAddr],
) -> Result<TcpStream, String> {
    if let Some(proxy) = https_proxy_for_host(target_host) {
        return connect_via_http_proxy(&proxy, target_host, target_port).await;
    }
    for &sa in validated_addrs {
        if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(sa)).await {
            let _ = s.set_nodelay(true);
            return Ok(s);
        }
    }
    Err(format!("failed to connect to {target_host}:{target_port}"))
}

// ── DERP v2 Wire Frame Codec & Async Client ─────────────────────────────────

#[derive(Debug, Clone)]
pub enum DerpEvent {
    RecvPacket { src_node: [u8; 32], payload: Vec<u8> },
    PeerGone { node: [u8; 32] },
    KeepAlive,
    Ping([u8; 8]),
    Pong([u8; 8]),
}

pub async fn write_derp_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    frame_type: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut hdr = [0u8; 5];
    hdr[0] = frame_type;
    hdr[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    w.write_all(&hdr).await.map_err(|e| format!("DERP write hdr: {e}"))?;
    if !payload.is_empty() {
        w.write_all(payload)
            .await
            .map_err(|e| format!("DERP write payload: {e}"))?;
    }
    w.flush().await.map_err(|e| format!("DERP flush: {e}"))?;
    Ok(())
}

pub async fn read_derp_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("DERP read hdr: {e}"))?;
    let ftype = hdr[0];
    let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_DERP_FRAME_BYTES {
        return Err(format!("DERP frame exceeds 256 KiB cap ({len} bytes)"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)
            .await
            .map_err(|e| format!("DERP read payload: {e}"))?;
    }
    Ok((ftype, payload))
}

pub enum DerpTransportStream {
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    PlainTest(TcpStream),
}

impl AsyncRead for DerpTransportStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::PlainTest(s) => std::pin::Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for DerpTransportStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::PlainTest(s) => std::pin::Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
            Self::PlainTest(s) => std::pin::Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::PlainTest(s) => std::pin::Pin::new(s).poll_shutdown(cx),
        }
    }
}

// ── RFC 6455 Binary WebSocket Framing for DERP Fallback (`derpwebsocket.go`) ─

fn ws_accept_key(sec_ws_key: &str) -> String {
    let mut input = Vec::with_capacity(sec_ws_key.len() + 36);
    input.extend_from_slice(sec_ws_key.as_bytes());
    input.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);
    base64_std_encode(digest.as_ref())
}

async fn write_ws_client_frame<W: AsyncWrite + Unpin>(
    w: &mut W,
    opcode: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut mask = [0u8; 4];
    SystemRandom::new()
        .fill(&mut mask)
        .map_err(|_| "CSPRNG failure".to_string())?;
    let mut hdr = Vec::with_capacity(14);
    hdr.push(0x80 | (opcode & 0x0f));
    let len = payload.len();
    if len < 126 {
        hdr.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        hdr.push(0x80 | 126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(0x80 | 127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    hdr.extend_from_slice(&mask);
    w.write_all(&hdr)
        .await
        .map_err(|e| format!("DERP-WS write hdr: {e}"))?;
    if !payload.is_empty() {
        let mut masked = payload.to_vec();
        for (i, b) in masked.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        w.write_all(&masked)
            .await
            .map_err(|e| format!("DERP-WS write payload: {e}"))?;
    }
    w.flush()
        .await
        .map_err(|e| format!("DERP-WS flush: {e}"))?;
    Ok(())
}

async fn read_ws_server_message<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u8, Vec<u8>), String> {
    let mut out = Vec::new();
    let mut first_opcode = 0u8;
    loop {
        let mut h2 = [0u8; 2];
        r.read_exact(&mut h2)
            .await
            .map_err(|e| format!("DERP-WS read hdr: {e}"))?;
        let fin = (h2[0] & 0x80) != 0;
        let opcode = h2[0] & 0x0f;
        let masked = (h2[1] & 0x80) != 0;
        let mut len = (h2[1] & 0x7f) as usize;
        if len == 126 {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)
                .await
                .map_err(|e| format!("DERP-WS read len16: {e}"))?;
            len = u16::from_be_bytes(b) as usize;
        } else if len == 127 {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)
                .await
                .map_err(|e| format!("DERP-WS read len64: {e}"))?;
            len = usize::try_from(u64::from_be_bytes(b))
                .map_err(|_| "DERP-WS frame len overflow".to_string())?;
        }
        if len > MAX_DERP_FRAME_BYTES + 16 || out.len().saturating_add(len) > MAX_DERP_FRAME_BYTES + 16 {
            return Err(format!("DERP-WS frame exceeds cap ({len} bytes)"));
        }
        let mut mask = [0u8; 4];
        if masked {
            r.read_exact(&mut mask)
                .await
                .map_err(|e| format!("DERP-WS read mask: {e}"))?;
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            r.read_exact(&mut payload)
                .await
                .map_err(|e| format!("DERP-WS read payload: {e}"))?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i & 3];
                }
            }
        }
        if opcode == 0x08 {
            return Err("DERP-WS server sent close frame".to_string());
        }
        if opcode == 0x09 || opcode == 0x0a {
            continue; // ignore WS control ping/pong frames
        }
        if opcode != 0 {
            first_opcode = opcode;
        }
        out.extend_from_slice(&payload);
        if fin {
            return Ok((first_opcode, out));
        }
    }
}

async fn write_derp_frame_ws<W: AsyncWrite + Unpin>(
    w: &mut W,
    frame_type: u8,
    payload: &[u8],
) -> Result<(), String> {
    let mut raw = Vec::with_capacity(5 + payload.len());
    raw.push(frame_type);
    raw.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    raw.extend_from_slice(payload);
    write_ws_client_frame(w, 0x02, &raw).await
}

async fn read_derp_frame_ws<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
) -> Result<(u8, Vec<u8>), String> {
    while buf.len() < 5 {
        let (_, msg) = read_ws_server_message(r).await?;
        buf.extend_from_slice(&msg);
    }
    let ftype = buf[0];
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > MAX_DERP_FRAME_BYTES {
        return Err(format!("DERP-WS frame exceeds 256 KiB cap ({len} bytes)"));
    }
    while buf.len() < 5 + len {
        let (_, msg) = read_ws_server_message(r).await?;
        buf.extend_from_slice(&msg);
    }
    let payload = buf[5..5 + len].to_vec();
    buf.drain(..5 + len);
    Ok((ftype, payload))
}

pub struct DerpHttpOptions {
    pub path: String,
    pub auth_header: Option<(String, String)>,
}

impl Default for DerpHttpOptions {
    fn default() -> Self {
        Self {
            path: "/derp".to_string(),
            auth_header: None,
        }
    }
}

impl DerpHttpOptions {
    pub fn effective_path(&self) -> &str {
        let p = self.path.trim();
        if p.starts_with('/') && !p.is_empty() {
            p
        } else {
            "/derp"
        }
    }
}

fn parse_http_status_code(status_line: &str) -> Option<u16> {
    let mut parts = status_line.split_whitespace();
    let proto = parts.next()?;
    if !proto.to_ascii_uppercase().starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn extract_status_code_from_err(err: &str) -> Option<u16> {
    if let Some(pos) = err.find("HTTP ") {
        let rest = &err[pos + 5..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 3
            && let Ok(code) = digits.parse::<u16>()
        {
            return Some(code);
        }
    }
    if let Some(pos) = err.find("HTTP/") {
        let rest = &err[pos..];
        if let Some(code) = parse_http_status_code(rest) {
            return Some(code);
        }
    }
    None
}

/// Live-tests a configured private self-hosted DERP server: validates TLS (including custom CA,
/// SHA-256 leaf pin, and optional client mTLS cert), sends the configured access key header &
/// custom DERP path, checks HTTP 101 upgrade (`Upgrade: DERP` or `Upgrade: websocket`), verifies
/// `DERP🔑` magic + NaCl `ClientInfo`/`ServerInfo` handshake, and returns structured JSON.
pub async fn test_private_derp_server(
    srv: &PrivateDerpServer,
    base_cfg: &DerpConfig,
) -> serde_json::Value {
    let t0 = Instant::now();
    let has_auth_key = srv
        .auth_key
        .as_deref()
        .is_some_and(|k| !k.trim().is_empty());
    let host_display = srv
        .hostname
        .clone()
        .or_else(|| srv.ipv4.clone())
        .or_else(|| srv.ipv6.clone())
        .or_else(|| srv.derp_map_url.clone())
        .unwrap_or_else(|| srv.id.clone());
    let path_display = srv.effective_derp_path().to_string();

    if let Err(e) = srv.validate() {
        return json!({
            "ok": false,
            "server_id": srv.id,
            "server_name": srv.name,
            "host": host_display,
            "port": srv.derp_port,
            "path": path_display,
            "has_auth_key": has_auth_key,
            "latency_ms": t0.elapsed().as_millis() as u64,
            "transport": serde_json::Value::Null,
            "status_code": serde_json::Value::Null,
            "error": e,
        });
    }

    let mut test_cfg = base_cfg.clone();
    test_cfg.mode = DerpMode::Private;
    test_cfg.active_server = Some(srv.id.clone());
    if !test_cfg.servers.iter().any(|s| s.id == srv.id) {
        test_cfg.servers.push(srv.clone());
    } else if let Some(slot) = test_cfg.servers.iter_mut().find(|s| s.id == srv.id) {
        *slot = srv.clone();
    }

    let region = match select_server_derp_region(&test_cfg).await {
        Ok(r) => r,
        Err(e) => {
            let status_code = extract_status_code_from_err(&e);
            return json!({
                "ok": false,
                "server_id": srv.id,
                "server_name": srv.name,
                "host": host_display,
                "port": srv.derp_port,
                "path": path_display,
                "has_auth_key": has_auth_key,
                "latency_ms": t0.elapsed().as_millis() as u64,
                "transport": serde_json::Value::Null,
                "status_code": status_code,
                "error": e,
            });
        }
    };
    let Some(node) = region.nodes.first().cloned() else {
        return json!({
            "ok": false,
            "server_id": srv.id,
            "server_name": srv.name,
            "host": host_display,
            "port": srv.derp_port,
            "path": path_display,
            "has_auth_key": has_auth_key,
            "latency_ms": t0.elapsed().as_millis() as u64,
            "transport": serde_json::Value::Null,
            "status_code": serde_json::Value::Null,
            "error": "resolved DERP region contains no relay nodes",
        });
    };

    let mut ephem_priv = [0u8; 32];
    let _ = SystemRandom::new().fill(&mut ephem_priv);
    let ephem_priv = crate::cbor_wire::clamp_curve25519(ephem_priv);

    let connect_res = tokio::time::timeout(
        Duration::from_secs(10),
        DerpClient::connect(&node, &ephem_priv, &test_cfg, false),
    )
    .await;
    let latency_ms = t0.elapsed().as_millis() as u64;
    match connect_res {
        Ok(Ok(client)) => {
            let transport = if client.is_ws_mode() {
                "websocket"
            } else {
                "derp"
            };
            json!({
                "ok": true,
                "server_id": srv.id,
                "server_name": srv.name,
                "host": node.host_name,
                "port": if node.derp_port > 0 { node.derp_port } else { 443 },
                "path": path_display,
                "has_auth_key": has_auth_key,
                "latency_ms": latency_ms,
                "transport": transport,
                "status_code": 101,
                "error": serde_json::Value::Null,
            })
        }
        Ok(Err(e)) => {
            let status_code = extract_status_code_from_err(&e);
            json!({
                "ok": false,
                "server_id": srv.id,
                "server_name": srv.name,
                "host": node.host_name,
                "port": if node.derp_port > 0 { node.derp_port } else { 443 },
                "path": path_display,
                "has_auth_key": has_auth_key,
                "latency_ms": latency_ms,
                "transport": serde_json::Value::Null,
                "status_code": status_code,
                "error": e,
            })
        }
        Err(_) => json!({
            "ok": false,
            "server_id": srv.id,
            "server_name": srv.name,
            "host": node.host_name,
            "port": if node.derp_port > 0 { node.derp_port } else { 443 },
            "path": path_display,
            "has_auth_key": has_auth_key,
            "latency_ms": latency_ms,
            "transport": serde_json::Value::Null,
            "status_code": serde_json::Value::Null,
            "error": format!("DERP test timed out after 10s connecting to {}", node.host_name),
        }),
    }
}

pub struct DerpClient {
    reader: tokio::io::ReadHalf<DerpTransportStream>,
    writer: tokio::io::WriteHalf<DerpTransportStream>,
    ws_mode: bool,
    ws_rx_buf: Vec<u8>,
    pub server_key: [u8; 32],
    pub region_id: i64,
}

impl DerpClient {
    /// Connects to the first reachable DERP node in `region.nodes` (HA failover across nodes).
    pub async fn connect_region(
        region: &WireRegion,
        node_priv: &[u8; 32],
        derp_cfg: &DerpConfig,
        preferred: bool,
    ) -> Result<(Self, WireNode), String> {
        if region.nodes.is_empty() {
            return Err("DERP region contains no relay nodes".to_string());
        }
        let mut last_err = String::new();
        for node in &region.nodes {
            match Self::connect(node, node_priv, derp_cfg, preferred).await {
                Ok(client) => return Ok((client, node.clone())),
                Err(e) => last_err = e,
            }
        }
        Err(format!(
            "all {} DERP node(s) in region {} failed (last error: {last_err})",
            region.nodes.len(),
            region.region_id
        ))
    }

    /// Resolves authoritative `(dial_target, port, sni_host, matched_private)` for a `WireNode`.
    /// Security: when `node.host_name` matches a local configured `PrivateDerpServer`, ALWAYS
    /// use the local config's host/IP/port/SNI — NEVER an untrusted `tc...` node's `ipv4`/`cert_name`
    /// override — so a crafted `tc...` address can NEVER redirect a private `auth_key` to an attacker!
    fn resolve_effective_dial_target(
        node: &WireNode,
        derp_cfg: &DerpConfig,
    ) -> (String, u16, String, Option<PrivateDerpServer>) {
        if let Some(srv) = is_approved_private_derp_host(&node.host_name, derp_cfg) {
            let port = if srv.derp_port > 0 { srv.derp_port } else { 443 };
            let dial_target = srv
                .ipv4
                .as_deref()
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                .or_else(|| {
                    srv.ipv6
                        .as_deref()
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
                })
                .or(srv.hostname.as_deref())
                .unwrap_or(node.host_name.as_str())
                .to_string();
            let sni_host = srv
                .hostname
                .clone()
                .unwrap_or_else(|| dial_target.clone());
            return (dial_target, port, sni_host, Some(srv));
        }
        let port = if node.derp_port > 0 {
            node.derp_port as u16
        } else {
            443
        };
        let dial_target = if !node.ipv4.is_empty() && !node.ipv4.eq_ignore_ascii_case("none") {
            node.ipv4.clone()
        } else if !node.ipv6.is_empty() && !node.ipv6.eq_ignore_ascii_case("none") {
            node.ipv6.clone()
        } else {
            node.host_name.clone()
        };
        let sni_host = if !node.cert_name.is_empty() {
            node.cert_name.clone()
        } else {
            node.host_name.clone()
        };
        (dial_target, port, sni_host, None)
    }

    async fn open_transport_stream(
        node: &WireNode,
        derp_cfg: &DerpConfig,
    ) -> Result<DerpTransportStream, String> {
        #[cfg(test)]
        if node.insecure_for_tests && node.host_name == "127.0.0.1" && node.derp_port > 0 {
            let tcp = TcpStream::connect(("127.0.0.1", node.derp_port as u16))
                .await
                .map_err(|e| format!("test DERP connect: {e}"))?;
            let _ = tcp.set_nodelay(true);
            return Ok(DerpTransportStream::PlainTest(tcp));
        }
        let (dial_target, port, sni_host, matched_private) =
            Self::resolve_effective_dial_target(node, derp_cfg);
        let addrs = resolve_and_validate_derp_host(&dial_target, port, derp_cfg)?;
        let tcp = connect_tcp_direct_or_proxy(&sni_host, port, &addrs)
            .await
            .map_err(|e| {
                format!(
                    "failed to connect to DERP node {} ({}:{}): {e}",
                    sni_host, dial_target, port
                )
            })?;

        let private_ca = matched_private
            .as_ref()
            .and_then(|s| s.ca_pem_path.as_deref())
            .and_then(|p| read_non_symlink_pem_file(p).ok());
        let client_mtls = match matched_private.as_ref() {
            Some(srv) => load_private_client_mtls(srv)?,
            None => None,
        };
        let tls_cfg = build_webpki_tls_config(
            private_ca.as_deref(),
            client_mtls.as_ref().map(|(c, k)| (c.as_str(), k.as_str())),
        )?;
        let sni = ServerName::try_from(sni_host.clone())
            .map_err(|_| format!("invalid DERP SNI hostname '{sni_host}'"))?;
        let tls = tokio::time::timeout(
            Duration::from_secs(8),
            TlsConnector::from(tls_cfg).connect(sni, tcp),
        )
        .await
        .map_err(|_| format!("DERP TLS handshake timed out for {sni_host}"))?
        .map_err(|e| format!("DERP TLS handshake failed for {sni_host}: {e}"))?;
        // Enforce optional SHA-256 leaf cert pin for self-hosted private DERP servers
        if let Some(expected_pin) = matched_private
            .as_ref()
            .and_then(|s| s.cert_sha256.as_deref())
            .filter(|p| !p.trim().is_empty())
        {
            let (_, conn) = tls.get_ref();
            let leaf = conn
                .peer_certificates()
                .and_then(|cs| cs.first())
                .ok_or_else(|| "private DERP peer presented no TLS leaf certificate".to_string())?;
            let actual_fp = lattice_core::sha256_hex(leaf.as_ref());
            if !lattice_core::constant_time_eq(
                actual_fp.as_bytes(),
                expected_pin.trim().to_ascii_lowercase().as_bytes(),
            ) {
                return Err(format!(
                    "private DERP TLS certificate pin mismatch for {sni_host}: got {actual_fp}, expected {expected_pin}"
                ));
            }
        }
        Ok(DerpTransportStream::Tls(Box::new(tls)))
    }

    /// Connects to a Tailscale DERP v2 node, attempting HTTP `Upgrade: DERP` first and
    /// automatically falling back to DERP-over-WebSocket (`Upgrade: websocket`, `derpwebsocket.go`
    /// parity) when a corporate/AWS TLS-inspecting proxy rejects `Upgrade: DERP`.
    ///
    /// Auth headers (`auth_key`) and custom `derp_path` are ONLY attached when `node.host_name`
    /// matches an explicitly configured private DERP server in `derp_cfg` — NEVER sent to public
    /// Tailscale DERP hosts! HTTP 401/403 fails immediately without falling back to WebSocket.
    pub async fn connect(
        node: &WireNode,
        node_priv: &[u8; 32],
        derp_cfg: &DerpConfig,
        preferred: bool,
    ) -> Result<Self, String> {
        let http_opts = Self::http_options_for_node(node, derp_cfg);
        let stream = Self::open_transport_stream(node, derp_cfg).await?;
        match Self::handshake_on_stream_with_opts(
            stream,
            &node.host_name,
            node.region_id,
            node_priv,
            preferred,
            &http_opts,
        )
        .await
        {
            Ok(client) => Ok(client),
            Err(primary_err) if primary_err.contains("DERP server rejected upgrade") => {
                // Retry via RFC 6455 WebSocket upgrade (`derpwebsocket.go` fallback)
                let ws_stream = Self::open_transport_stream(node, derp_cfg).await?;
                Self::handshake_on_websocket_with_opts(
                    ws_stream,
                    &node.host_name,
                    node.region_id,
                    node_priv,
                    preferred,
                    &http_opts,
                )
                .await
                .map_err(|ws_err| format!("{primary_err}; WebSocket fallback failed: {ws_err}"))
            }
            Err(e) => Err(e),
        }
    }

    pub fn http_options_for_node(node: &WireNode, derp_cfg: &DerpConfig) -> DerpHttpOptions {
        if let Some(srv) = is_approved_private_derp_host(&node.host_name, derp_cfg) {
            DerpHttpOptions {
                path: srv.effective_derp_path().to_string(),
                auth_header: srv.formatted_auth_header(),
            }
        } else {
            DerpHttpOptions::default()
        }
    }

    pub fn is_ws_mode(&self) -> bool {
        self.ws_mode
    }

    async fn read_http_upgrade_headers(stream: &mut DerpTransportStream) -> Result<String, String> {
        let mut hdr_buf = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        loop {
            stream
                .read_exact(&mut byte)
                .await
                .map_err(|e| format!("DERP upgrade response read: {e}"))?;
            hdr_buf.push(byte[0]);
            if hdr_buf.len() >= 4 && &hdr_buf[hdr_buf.len() - 4..] == b"\r\n\r\n" {
                break;
            }
            if hdr_buf.len() > 8192 {
                return Err("DERP HTTP upgrade response header too large".to_string());
            }
        }
        Ok(String::from_utf8_lossy(&hdr_buf).into_owned())
    }

    async fn complete_derp_v2_handshake(
        mut stream: DerpTransportStream,
        region_id: i64,
        node_priv: &[u8; 32],
        preferred: bool,
        ws_mode: bool,
    ) -> Result<Self, String> {
        let mut ws_rx_buf = Vec::new();
        // 2. Read FrameServerKey (0x01): 8-byte DERP_MAGIC + 32-byte server pubkey
        let (ft, sk_payload) = if ws_mode {
            read_derp_frame_ws(&mut stream, &mut ws_rx_buf).await?
        } else {
            read_derp_frame(&mut stream).await?
        };
        if ft != FRAME_SERVER_KEY || sk_payload.len() < 40 || sk_payload[..8] != DERP_MAGIC {
            return Err("invalid DERP ServerKey frame".to_string());
        }
        let mut server_key = [0u8; 32];
        server_key.copy_from_slice(&sk_payload[8..40]);

        // 3. Send FrameClientInfo (0x02): node_pub[32] || nonce[24] || nacl_box(priv, srv_pub, nonce, json)
        let node_pub = x25519_public(node_priv);
        let mut nonce = [0u8; 24];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "CSPRNG failure".to_string())?;
        let client_info_json = json!({ "version": 2 }).to_string();
        let boxed = try_box_seal(node_priv, &server_key, &nonce, client_info_json.as_bytes())
            .map_err(|e| format!("DERP server presented invalid/low-order public key: {e}"))?;
        let mut ci_payload = Vec::with_capacity(32 + 24 + boxed.len());
        ci_payload.extend_from_slice(&node_pub);
        ci_payload.extend_from_slice(&nonce);
        ci_payload.extend_from_slice(&boxed);
        if ws_mode {
            write_derp_frame_ws(&mut stream, FRAME_CLIENT_INFO, &ci_payload).await?;
        } else {
            write_derp_frame(&mut stream, FRAME_CLIENT_INFO, &ci_payload).await?;
        }

        // 4. Read FrameServerInfo (0x03) and verify server decryption
        let (ft2, si_payload) = if ws_mode {
            read_derp_frame_ws(&mut stream, &mut ws_rx_buf).await?
        } else {
            read_derp_frame(&mut stream).await?
        };
        if ft2 != FRAME_SERVER_INFO || si_payload.len() < 24 + 16 {
            return Err(format!("expected DERP ServerInfo frame, got 0x{ft2:02x}"));
        }
        let mut srv_nonce = [0u8; 24];
        srv_nonce.copy_from_slice(&si_payload[..24]);
        let _srv_info = box_open(node_priv, &server_key, &srv_nonce, &si_payload[24..])
            .map_err(|e| format!("DERP ServerInfo NaCl box verify failed: {e}"))?;

        // 5. NotePreferred
        if ws_mode {
            write_derp_frame_ws(&mut stream, FRAME_NOTE_PREFERRED, &[u8::from(preferred)]).await?;
        } else {
            write_derp_frame(&mut stream, FRAME_NOTE_PREFERRED, &[u8::from(preferred)]).await?;
        }

        let (reader, writer) = tokio::io::split(stream);
        Ok(Self {
            reader,
            writer,
            ws_mode,
            ws_rx_buf,
            server_key,
            region_id,
        })
    }

    pub async fn handshake_on_stream(
        stream: DerpTransportStream,
        host_header: &str,
        region_id: i64,
        node_priv: &[u8; 32],
        preferred: bool,
    ) -> Result<Self, String> {
        Self::handshake_on_stream_with_opts(
            stream,
            host_header,
            region_id,
            node_priv,
            preferred,
            &DerpHttpOptions::default(),
        )
        .await
    }

    pub async fn handshake_on_stream_with_opts(
        mut stream: DerpTransportStream,
        host_header: &str,
        region_id: i64,
        node_priv: &[u8; 32],
        preferred: bool,
        opts: &DerpHttpOptions,
    ) -> Result<Self, String> {
        if host_header.is_empty() || host_header.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err("invalid DERP Host header (contains whitespace or control characters)".to_string());
        }
        let path = opts.effective_path();
        if path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err("invalid DERP request path".to_string());
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut upgrade_req = format!(
                "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: DERP\r\nConnection: Upgrade\r\nUser-Agent: lattice-tailcat-rs/1\r\n"
            );
            if let Some((ref hdr_name, ref hdr_val)) = opts.auth_header {
                upgrade_req.push_str(&format!("{hdr_name}: {hdr_val}\r\n"));
            }
            upgrade_req.push_str("\r\n");
            stream
                .write_all(upgrade_req.as_bytes())
                .await
                .map_err(|e| format!("DERP upgrade write: {e}"))?;
            stream.flush().await.ok();

            let head_str = Self::read_http_upgrade_headers(&mut stream).await?;
            let status_line = head_str.lines().next().unwrap_or("");
            let status_code = parse_http_status_code(status_line);
            if status_code == Some(401) || status_code == Some(403) {
                return Err(format!(
                    "DERP server rejected access key (HTTP {}) — check --derp-key / Access key",
                    status_code.unwrap()
                ));
            }
            if status_code != Some(101) {
                return Err(format!("DERP server rejected upgrade: {status_line}"));
            }
            Self::complete_derp_v2_handshake(stream, region_id, node_priv, preferred, false).await
        })
        .await
        .map_err(|_| format!("DERP v2 handshake timed out after 10s for {host_header}"))?
    }

    pub async fn handshake_on_websocket(
        stream: DerpTransportStream,
        host_header: &str,
        region_id: i64,
        node_priv: &[u8; 32],
        preferred: bool,
    ) -> Result<Self, String> {
        Self::handshake_on_websocket_with_opts(
            stream,
            host_header,
            region_id,
            node_priv,
            preferred,
            &DerpHttpOptions::default(),
        )
        .await
    }

    pub async fn handshake_on_websocket_with_opts(
        mut stream: DerpTransportStream,
        host_header: &str,
        region_id: i64,
        node_priv: &[u8; 32],
        preferred: bool,
        opts: &DerpHttpOptions,
    ) -> Result<Self, String> {
        if host_header.is_empty() || host_header.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err("invalid DERP-WS Host header (contains whitespace or control characters)".to_string());
        }
        let path = opts.effective_path();
        if path.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err("invalid DERP-WS request path".to_string());
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut raw_key = [0u8; 16];
            SystemRandom::new()
                .fill(&mut raw_key)
                .map_err(|_| "CSPRNG failure".to_string())?;
            let ws_key = base64_std_encode(&raw_key);
            let expected_accept = ws_accept_key(&ws_key);
            let mut upgrade_req = format!(
                "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: derp\r\nUser-Agent: lattice-tailcat-rs/1\r\n"
            );
            if let Some((ref hdr_name, ref hdr_val)) = opts.auth_header {
                upgrade_req.push_str(&format!("{hdr_name}: {hdr_val}\r\n"));
            }
            upgrade_req.push_str("\r\n");
            stream
                .write_all(upgrade_req.as_bytes())
                .await
                .map_err(|e| format!("DERP-WS upgrade write: {e}"))?;
            stream.flush().await.ok();

            let head_str = Self::read_http_upgrade_headers(&mut stream).await?;
            let status_line = head_str.lines().next().unwrap_or("");
            let status_code = parse_http_status_code(status_line);
            if status_code == Some(401) || status_code == Some(403) {
                return Err(format!(
                    "DERP server rejected access key (HTTP {}) — check --derp-key / Access key",
                    status_code.unwrap()
                ));
            }
            if status_code != Some(101) {
                return Err(format!("DERP-WS server rejected upgrade: {status_line}"));
            }
            let accept_hdr = head_str.lines().find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-accept")
                    .then(|| v.trim().to_string())
            });
            if accept_hdr.as_deref() != Some(expected_accept.as_str()) {
                return Err("DERP-WS Sec-WebSocket-Accept mismatch".to_string());
            }
            Self::complete_derp_v2_handshake(stream, region_id, node_priv, preferred, true).await
        })
        .await
        .map_err(|_| format!("DERP-WS v2 handshake timed out after 10s for {host_header}"))?
    }

    pub fn into_split(self) -> (DerpReader, DerpWriter) {
        (
            DerpReader {
                reader: self.reader,
                ws_mode: self.ws_mode,
                ws_rx_buf: self.ws_rx_buf,
            },
            DerpWriter {
                writer: self.writer,
                ws_mode: self.ws_mode,
            },
        )
    }
}

pub struct DerpReader {
    reader: tokio::io::ReadHalf<DerpTransportStream>,
    ws_mode: bool,
    ws_rx_buf: Vec<u8>,
}

impl DerpReader {
    pub async fn recv(&mut self) -> Result<DerpEvent, String> {
        loop {
            let (ftype, payload) = if self.ws_mode {
                read_derp_frame_ws(&mut self.reader, &mut self.ws_rx_buf).await?
            } else {
                read_derp_frame(&mut self.reader).await?
            };
            match ftype {
                FRAME_RECV_PACKET => {
                    if payload.len() < 32 {
                        continue;
                    }
                    let mut src_node = [0u8; 32];
                    src_node.copy_from_slice(&payload[..32]);
                    return Ok(DerpEvent::RecvPacket {
                        src_node,
                        payload: payload[32..].to_vec(),
                    });
                }
                FRAME_PEER_GONE => {
                    if payload.len() >= 32 {
                        let mut node = [0u8; 32];
                        node.copy_from_slice(&payload[..32]);
                        return Ok(DerpEvent::PeerGone { node });
                    }
                }
                FRAME_KEEP_ALIVE => return Ok(DerpEvent::KeepAlive),
                FRAME_PING if payload.len() >= 8 => {
                    let mut d = [0u8; 8];
                    d.copy_from_slice(&payload[..8]);
                    return Ok(DerpEvent::Ping(d));
                }
                FRAME_PONG if payload.len() >= 8 => {
                    let mut d = [0u8; 8];
                    d.copy_from_slice(&payload[..8]);
                    return Ok(DerpEvent::Pong(d));
                }
                _ => {}
            }
        }
    }
}

pub struct DerpWriter {
    writer: tokio::io::WriteHalf<DerpTransportStream>,
    ws_mode: bool,
}

impl DerpWriter {
    async fn write_frame(&mut self, frame_type: u8, payload: &[u8]) -> Result<(), String> {
        if self.ws_mode {
            write_derp_frame_ws(&mut self.writer, frame_type, payload).await
        } else {
            write_derp_frame(&mut self.writer, frame_type, payload).await
        }
    }

    pub async fn send_packet(&mut self, dst_node: &[u8; 32], pkt: &[u8]) -> Result<(), String> {
        let mut payload = Vec::with_capacity(32 + pkt.len());
        payload.extend_from_slice(dst_node);
        payload.extend_from_slice(pkt);
        self.write_frame(FRAME_SEND_PACKET, &payload).await
    }

    pub async fn send_keepalive(&mut self) -> Result<(), String> {
        self.write_frame(FRAME_KEEP_ALIVE, &[]).await
    }

    pub async fn send_ping(&mut self, data: &[u8; 8]) -> Result<(), String> {
        self.write_frame(FRAME_PING, data).await
    }

    pub async fn send_pong(&mut self, data: &[u8; 8]) -> Result<(), String> {
        self.write_frame(FRAME_PONG, data).await
    }
}

/// In-process Tailscale DERP v2 relay server for unit & end-to-end integration tests.
/// Speaks the exact binary DERP v2 protocol (HTTP 101 `Upgrade: DERP`, `DERP🔑`, NaCl `ClientInfo`/`ServerInfo`,
/// `SendPacket` -> `RecvPacket` routing by 32-byte `NodePublic`).
#[cfg(test)]
pub mod test_derp {
    use super::*;
    use std::sync::Mutex;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    pub struct MockDerpServer {
        pub addr: SocketAddr,
        pub server_pub: [u8; 32],
        shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Drop for MockDerpServer {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown.take() {
                let _ = tx.send(());
            }
        }
    }

    impl MockDerpServer {
        pub async fn spawn() -> Self {
            let mut srv_priv = [0u8; 32];
            SystemRandom::new().fill(&mut srv_priv).unwrap();
            let srv_priv = crate::cbor_wire::clamp_curve25519(srv_priv);
            let server_pub = x25519_public(&srv_priv);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let peers: Arc<Mutex<HashMap<[u8; 32], mpsc::UnboundedSender<(u8, Vec<u8>)>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let (tx, mut rx) = tokio::sync::oneshot::channel();

            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut rx => break,
                        res = listener.accept() => {
                            let Ok((mut tcp, _)) = res else { break };
                            let peers_c = peers.clone();
                            tokio::spawn(async move {
                                // Read HTTP upgrade request
                                let mut hdr = Vec::new();
                                let mut b = [0u8; 1];
                                while tcp.read_exact(&mut b).await.is_ok() {
                                    hdr.push(b[0]);
                                    if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                                        break;
                                    }
                                }
                                let _ = tcp
                                    .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: DERP\r\nConnection: Upgrade\r\n\r\n")
                                    .await;

                                // FrameServerKey
                                let mut sk = Vec::with_capacity(40);
                                sk.extend_from_slice(&DERP_MAGIC);
                                sk.extend_from_slice(&server_pub);
                                if write_derp_frame(&mut tcp, FRAME_SERVER_KEY, &sk).await.is_err() {
                                    return;
                                }

                                // Read FrameClientInfo
                                let Ok((ft, ci)) = read_derp_frame(&mut tcp).await else { return };
                                if ft != FRAME_CLIENT_INFO || ci.len() < 32 + 24 + 16 {
                                    return;
                                }
                                let mut client_pub = [0u8; 32];
                                client_pub.copy_from_slice(&ci[..32]);
                                let mut nonce = [0u8; 24];
                                nonce.copy_from_slice(&ci[32..56]);
                                if box_open(&srv_priv, &client_pub, &nonce, &ci[56..]).is_err() {
                                    return;
                                }

                                // Send FrameServerInfo
                                let mut srv_nonce = [0u8; 24];
                                SystemRandom::new().fill(&mut srv_nonce).unwrap();
                                let si_box = try_box_seal(&srv_priv, &client_pub, &srv_nonce, br#"{"version":2}"#).unwrap();
                                let mut si_pl = Vec::with_capacity(24 + si_box.len());
                                si_pl.extend_from_slice(&srv_nonce);
                                si_pl.extend_from_slice(&si_box);
                                if write_derp_frame(&mut tcp, FRAME_SERVER_INFO, &si_pl).await.is_err() {
                                    return;
                                }

                                let (ptx, mut prx) = mpsc::unbounded_channel::<(u8, Vec<u8>)>();
                                peers_c.lock().unwrap().insert(client_pub, ptx.clone());

                                let (mut r, mut w) = tokio::io::split(tcp);
                                let writer_task = tokio::spawn(async move {
                                    while let Some((ft, pl)) = prx.recv().await {
                                        if write_derp_frame(&mut w, ft, &pl).await.is_err() {
                                            break;
                                        }
                                    }
                                });

                                while let Ok((ftype, pl)) = read_derp_frame(&mut r).await {
                                    if ftype == FRAME_SEND_PACKET && pl.len() >= 32 {
                                        let mut dst = [0u8; 32];
                                        dst.copy_from_slice(&pl[..32]);
                                        let mut out_pl = Vec::with_capacity(32 + pl.len() - 32);
                                        out_pl.extend_from_slice(&client_pub);
                                        out_pl.extend_from_slice(&pl[32..]);
                                        if let Some(dst_tx) = peers_c.lock().unwrap().get(&dst).cloned() {
                                            let _ = dst_tx.send((FRAME_RECV_PACKET, out_pl));
                                        }
                                    } else if ftype == FRAME_PING && pl.len() == 8 {
                                        let _ = ptx.send((FRAME_PONG, pl));
                                    }
                                }
                                peers_c.lock().unwrap().remove(&client_pub);
                                writer_task.abort();
                            });
                        }
                    }
                }
            });

            Self {
                addr,
                server_pub,
                shutdown: Some(tx),
            }
        }

        pub fn wire_node(&self) -> WireNode {
            WireNode {
                name: "mock1a".to_string(),
                region_id: 999,
                host_name: "127.0.0.1".to_string(),
                cert_name: String::new(),
                ipv4: "127.0.0.1".to_string(),
                ipv6: "none".to_string(),
                stun_port: 0,
                derp_port: self.addr.port() as i64,
                insecure_for_tests: true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor_wire::derive_deterministic_keys;

    #[test]
    fn ssrf_guard_blocks_imds_loopback_nat64_and_mitm_insecure_flag() {
        assert!(is_blocked_derp_ip_addr("127.0.0.1".parse().unwrap()));
        assert!(is_blocked_derp_ip_addr("169.254.169.254".parse().unwrap()));
        assert!(is_blocked_derp_ip_addr("100.100.100.200".parse().unwrap()));
        assert!(is_blocked_derp_ip_addr("10.0.0.1".parse().unwrap()));
        assert!(is_blocked_derp_ip_addr("64:ff9b::169.254.169.254".parse().unwrap()));
        assert!(is_blocked_derp_ip_addr("fd00:ec2::254".parse().unwrap()));
        assert!(!is_blocked_derp_ip_addr("198.51.100.42".parse().unwrap()));

        let (priv_k, psk) = derive_deterministic_keys("ssrf-test-seed");
        let pub_k = x25519_public(&priv_k);
        let disco_pub = x25519_public(&crate::cbor_wire::disco_private_for_node(&priv_k));

        // 1. InsecureForTests MUST be rejected
        let mitm_ci = WireConnInfo {
            server_public: pub_k,
            server_disco_public: Some(disco_pub),
            preshared_key: psk.to_vec(),
            hybrid: false,
            regions: vec![WireRegion {
                region_id: 1,
                region_code: "1".into(),
                region_name: String::new(),
                nodes: vec![WireNode {
                    host_name: "derp.example.com".into(),
                    ipv4: "198.51.100.10".into(),
                    ipv6: "none".into(),
                    insecure_for_tests: true,
                    ..Default::default()
                }],
            }],
            region_id: 0,
        };
        assert!(validate_dial_addr(&mitm_ci.encode_addr(), &DerpConfig::default()).is_err());

        // 2. Private IP rejected in Public mode, accepted in Private mode when allowlisted
        let rfc1918_ci = WireConnInfo {
            server_public: pub_k,
            server_disco_public: Some(disco_pub),
            preshared_key: psk.to_vec(),
            hybrid: false,
            regions: vec![WireRegion {
                region_id: 900,
                region_code: "corp".into(),
                region_name: "Corp".into(),
                nodes: vec![WireNode {
                    host_name: "derp.corp.internal".into(),
                    ipv4: "10.20.30.40".into(),
                    ipv6: "none".into(),
                    derp_port: 443,
                    ..Default::default()
                }],
            }],
            region_id: 0,
        };
        let encoded = rfc1918_ci.encode_addr();
        assert!(validate_dial_addr(&encoded, &DerpConfig::default()).is_err());

        let mut priv_cfg = DerpConfig::default();
        priv_cfg.mode = DerpMode::Private;
        priv_cfg.servers.push(PrivateDerpServer {
            id: "corp".into(),
            name: "Corp DERP".into(),
            derp_map_url: None,
            hostname: Some("derp.corp.internal".into()),
            region_id: 901,
            derp_port: 443,
            stun_port: 3478,
            ipv4: Some("10.20.30.40".into()),
            ipv6: None,
            cert_sha256: None,
            ca_pem_path: None,
            allow_private_ip: true,
            auth_key: None,
            auth_header: None,
            derp_path: None,
            client_cert_path: None,
            client_key_path: None,
        });
        assert!(validate_dial_addr(&encoded, &priv_cfg).is_ok());
    }

    #[tokio::test]
    async fn mock_derp_v2_handshake_and_packet_relay() {
        let srv = test_derp::MockDerpServer::spawn().await;
        let (priv_a, _) = derive_deterministic_keys("derp-a");
        let (priv_b, _) = derive_deterministic_keys("derp-b");
        let pub_a = x25519_public(&priv_a);
        let pub_b = x25519_public(&priv_b);

        let tcp_a = TcpStream::connect(srv.addr).await.unwrap();
        let tcp_b = TcpStream::connect(srv.addr).await.unwrap();

        let client_a = DerpClient::handshake_on_stream(
            DerpTransportStream::PlainTest(tcp_a),
            "127.0.0.1",
            999,
            &priv_a,
            true,
        )
        .await
        .expect("client A DERP handshake");
        assert_eq!(client_a.server_key, srv.server_pub);

        let client_b = DerpClient::handshake_on_stream(
            DerpTransportStream::PlainTest(tcp_b),
            "127.0.0.1",
            999,
            &priv_b,
            true,
        )
        .await
        .expect("client B DERP handshake");

        let (mut ra, mut wa) = client_a.into_split();
        let (mut rb, mut wb) = client_b.into_split();

        wa.send_packet(&pub_b, b"ping via pure-rust DERP v2").await.unwrap();
        match rb.recv().await.unwrap() {
            DerpEvent::RecvPacket { src_node, payload } => {
                assert_eq!(src_node, pub_a);
                assert_eq!(payload, b"ping via pure-rust DERP v2");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        wb.send_packet(&pub_a, b"pong via pure-rust DERP v2").await.unwrap();
        match ra.recv().await.unwrap() {
            DerpEvent::RecvPacket { src_node, payload } => {
                assert_eq!(src_node, pub_b);
                assert_eq!(payload, b"pong via pure-rust DERP v2");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Verify FRAME_PING -> FRAME_PONG liveness round-trip
        let ping_nonce = *b"AWSLIVEN";
        wa.send_ping(&ping_nonce).await.unwrap();
        match ra.recv().await.unwrap() {
            DerpEvent::Pong(d) => assert_eq!(d, ping_nonce),
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    #[test]
    fn https_proxy_and_no_proxy_parser_handles_auth_ipv6_and_blocks_crlf() {
        let p = parse_http_proxy_url("http://user:pass@proxy.corp.example:3128").unwrap();
        assert_eq!(p.host, "proxy.corp.example");
        assert_eq!(p.port, 3128);
        assert!(p.basic_auth_b64.is_some());

        let v6 = parse_http_proxy_url("http://[::1]:8888").unwrap();
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.port, 8888);

        assert!(parse_http_proxy_url("http://evil.com\r\nX-Injected: 1:8080").is_none());
        assert!(host_matches_no_proxy("derp.internal.corp", ".internal.corp,localhost"));
        assert!(!host_matches_no_proxy("derp1.tailscale.com", ".internal.corp,localhost"));
        assert!(host_matches_no_proxy("anything.example", "*"));
    }

    #[tokio::test]
    async fn derp_automatic_websocket_fallback_when_upgrade_derp_rejected() {
        // Spawn a mock server that rejects `Upgrade: DERP` with HTTP 400 (like a TLS-inspecting
        // corporate proxy) and accepts `Upgrade: websocket` (`derpwebsocket.go` parity)!
        let mut srv_priv = [0u8; 32];
        SystemRandom::new().fill(&mut srv_priv).unwrap();
        let srv_priv = crate::cbor_wire::clamp_curve25519(srv_priv);
        let server_pub = x25519_public(&srv_priv);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv_task = tokio::spawn(async move {
            async fn write_ws_srv_frame<W: AsyncWrite + Unpin>(w: &mut W, ft: u8, pl: &[u8]) {
                let mut raw = Vec::with_capacity(5 + pl.len());
                raw.push(ft);
                raw.extend_from_slice(&(pl.len() as u32).to_be_bytes());
                raw.extend_from_slice(pl);
                let mut hdr = vec![0x82u8];
                if raw.len() < 126 {
                    hdr.push(raw.len() as u8);
                } else {
                    hdr.push(126);
                    hdr.extend_from_slice(&(raw.len() as u16).to_be_bytes());
                }
                w.write_all(&hdr).await.unwrap();
                w.write_all(&raw).await.unwrap();
                w.flush().await.unwrap();
            }

            for _ in 0..2 {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while tcp.read_exact(&mut b).await.is_ok() {
                    hdr.push(b[0]);
                    if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&hdr);
                if head.contains("Upgrade: DERP") {
                    let _ = tcp
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }
                let ws_key = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("sec-websocket-key").then(|| v.trim().to_string())
                    })
                    .unwrap();
                let accept = ws_accept_key(&ws_key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                tcp.write_all(resp.as_bytes()).await.unwrap();

                let mut sk = Vec::with_capacity(40);
                sk.extend_from_slice(&DERP_MAGIC);
                sk.extend_from_slice(&server_pub);
                write_ws_srv_frame(&mut tcp, FRAME_SERVER_KEY, &sk).await;

                let mut rx_buf = Vec::new();
                let (ft, ci) = read_derp_frame_ws(&mut tcp, &mut rx_buf).await.unwrap();
                assert_eq!(ft, FRAME_CLIENT_INFO);
                let mut cli_pub = [0u8; 32];
                cli_pub.copy_from_slice(&ci[..32]);
                let mut nonce = [0u8; 24];
                nonce.copy_from_slice(&ci[32..56]);
                assert!(box_open(&srv_priv, &cli_pub, &nonce, &ci[56..]).is_ok());

                let mut sn = [0u8; 24];
                SystemRandom::new().fill(&mut sn).unwrap();
                let si = try_box_seal(&srv_priv, &cli_pub, &sn, br#"{"version":2}"#).unwrap();
                let mut si_pl = Vec::with_capacity(24 + si.len());
                si_pl.extend_from_slice(&sn);
                si_pl.extend_from_slice(&si);
                write_ws_srv_frame(&mut tcp, FRAME_SERVER_INFO, &si_pl).await;

                // Read NotePreferred + Ping -> reply Pong over WebSocket!
                let (ft_np, _) = read_derp_frame_ws(&mut tcp, &mut rx_buf).await.unwrap();
                assert_eq!(ft_np, FRAME_NOTE_PREFERRED);
                let (ft_p, ping_pl) = read_derp_frame_ws(&mut tcp, &mut rx_buf).await.unwrap();
                assert_eq!(ft_p, FRAME_PING);
                write_ws_srv_frame(&mut tcp, FRAME_PONG, &ping_pl).await;
                break;
            }
        });

        let (cli_priv, _) = derive_deterministic_keys("derp-ws-fallback-cli");
        let node = WireNode {
            name: "ws-only".into(),
            region_id: 997,
            host_name: "127.0.0.1".into(),
            cert_name: String::new(),
            ipv4: "127.0.0.1".into(),
            ipv6: "none".into(),
            stun_port: 0,
            derp_port: port as i64,
            insecure_for_tests: true,
        };
        let client = DerpClient::connect(&node, &cli_priv, &DerpConfig::default(), true)
            .await
            .expect("DerpClient MUST automatically fall back to WebSocket on Upgrade: DERP rejection");
        assert!(client.ws_mode);
        assert_eq!(client.server_key, server_pub);

        let (mut r, mut w) = client.into_split();
        w.send_ping(b"WSPING01").await.unwrap();
        match r.recv().await.unwrap() {
            DerpEvent::Pong(d) => assert_eq!(&d, b"WSPING01"),
            other => panic!("expected Pong over WS, got {other:?}"),
        }
        let _ = srv_task.await;
    }

    #[tokio::test]
    async fn auth_gated_derp_upgrade_and_websocket_succeed_with_valid_key_and_custom_path() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut srv_priv = [0u8; 32];
        SystemRandom::new().fill(&mut srv_priv).unwrap();
        let srv_priv = crate::cbor_wire::clamp_curve25519(srv_priv);
        let server_pub = x25519_public(&srv_priv);

        // Mode 1: Upgrade: DERP on custom path /custom/derp with valid Bearer key
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen_attempts = Arc::new(AtomicUsize::new(0));
        let seen_c = seen_attempts.clone();
        let srv_task = tokio::spawn(async move {
            async fn write_ws_srv_frame<W: AsyncWrite + Unpin>(w: &mut W, ft: u8, pl: &[u8]) {
                let mut raw = Vec::with_capacity(5 + pl.len());
                raw.push(ft);
                raw.extend_from_slice(&(pl.len() as u32).to_be_bytes());
                raw.extend_from_slice(pl);
                let mut hdr = vec![0x82u8];
                if raw.len() < 126 {
                    hdr.push(raw.len() as u8);
                } else {
                    hdr.push(126);
                    hdr.extend_from_slice(&(raw.len() as u16).to_be_bytes());
                }
                w.write_all(&hdr).await.unwrap();
                w.write_all(&raw).await.unwrap();
                w.flush().await.unwrap();
            }

            // Connection 1: Upgrade: DERP succeeds with auth + /custom/derp
            // Connection 2: Upgrade: DERP rejected 400 (proxy), Connection 3: WS succeeds with auth + /custom/derp
            for conn_idx in 0..3 {
                let (mut tcp, _) = listener.accept().await.unwrap();
                seen_c.fetch_add(1, Ordering::SeqCst);
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while tcp.read_exact(&mut b).await.is_ok() {
                    hdr.push(b[0]);
                    if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&hdr);
                let req_line = head.lines().next().unwrap_or("");
                assert!(
                    req_line.starts_with("GET /custom/derp HTTP/1.1"),
                    "expected custom path /custom/derp, got: {req_line}"
                );
                let auth_val = head.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_string())
                });
                if auth_val.as_deref() != Some("Bearer relay-secret-42") {
                    let _ = tcp
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }

                if conn_idx == 1 && head.contains("Upgrade: DERP") {
                    let _ = tcp
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }

                if head.contains("Upgrade: websocket") {
                    let ws_key = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("sec-websocket-key")
                                .then(|| v.trim().to_string())
                        })
                        .unwrap();
                    let accept = ws_accept_key(&ws_key);
                    let resp = format!(
                        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    );
                    tcp.write_all(resp.as_bytes()).await.unwrap();
                    let mut sk = Vec::with_capacity(40);
                    sk.extend_from_slice(&DERP_MAGIC);
                    sk.extend_from_slice(&server_pub);
                    write_ws_srv_frame(&mut tcp, FRAME_SERVER_KEY, &sk).await;
                    let mut rx_buf = Vec::new();
                    let (ft, ci) = read_derp_frame_ws(&mut tcp, &mut rx_buf).await.unwrap();
                    assert_eq!(ft, FRAME_CLIENT_INFO);
                    let mut cli_pub = [0u8; 32];
                    cli_pub.copy_from_slice(&ci[..32]);
                    let mut sn = [0u8; 24];
                    SystemRandom::new().fill(&mut sn).unwrap();
                    let si = try_box_seal(&srv_priv, &cli_pub, &sn, br#"{"version":2}"#).unwrap();
                    let mut si_pl = Vec::with_capacity(24 + si.len());
                    si_pl.extend_from_slice(&sn);
                    si_pl.extend_from_slice(&si);
                    write_ws_srv_frame(&mut tcp, FRAME_SERVER_INFO, &si_pl).await;
                    let _ = read_derp_frame_ws(&mut tcp, &mut rx_buf).await;
                } else {
                    tcp.write_all(
                        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: DERP\r\nConnection: Upgrade\r\n\r\n",
                    )
                    .await
                    .unwrap();
                    let mut sk = Vec::with_capacity(40);
                    sk.extend_from_slice(&DERP_MAGIC);
                    sk.extend_from_slice(&server_pub);
                    write_derp_frame(&mut tcp, FRAME_SERVER_KEY, &sk).await.unwrap();
                    let (ft, ci) = read_derp_frame(&mut tcp).await.unwrap();
                    assert_eq!(ft, FRAME_CLIENT_INFO);
                    let mut cli_pub = [0u8; 32];
                    cli_pub.copy_from_slice(&ci[..32]);
                    let mut sn = [0u8; 24];
                    SystemRandom::new().fill(&mut sn).unwrap();
                    let si = try_box_seal(&srv_priv, &cli_pub, &sn, br#"{"version":2}"#).unwrap();
                    let mut si_pl = Vec::with_capacity(24 + si.len());
                    si_pl.extend_from_slice(&sn);
                    si_pl.extend_from_slice(&si);
                    write_derp_frame(&mut tcp, FRAME_SERVER_INFO, &si_pl).await.unwrap();
                    let _ = read_derp_frame(&mut tcp).await;
                }
            }
        });

        let (cli_priv, _) = derive_deterministic_keys("auth-derp-cli");
        let mut cfg = DerpConfig::default();
        cfg.mode = DerpMode::Private;
        cfg.active_server = Some("auth-srv".into());
        cfg.servers.push(PrivateDerpServer {
            id: "auth-srv".into(),
            name: "Auth DERP".into(),
            derp_map_url: None,
            hostname: Some("127.0.0.1".into()),
            region_id: 905,
            derp_port: port,
            stun_port: 3478,
            ipv4: Some("127.0.0.1".into()),
            ipv6: None,
            cert_sha256: None,
            ca_pem_path: None,
            allow_private_ip: true,
            auth_key: Some("relay-secret-42".into()),
            auth_header: None,
            derp_path: Some("/custom/derp".into()),
            client_cert_path: None,
            client_key_path: None,
        });
        let node = WireNode {
            name: "auth1a".into(),
            region_id: 905,
            host_name: "127.0.0.1".into(),
            cert_name: String::new(),
            ipv4: "127.0.0.1".into(),
            ipv6: "none".into(),
            stun_port: 0,
            derp_port: port as i64,
            insecure_for_tests: true,
        };

        // 1. Direct Upgrade: DERP succeeds with auth header + custom path
        let c1 = DerpClient::connect(&node, &cli_priv, &cfg, true)
            .await
            .expect("authenticated Upgrade: DERP must succeed");
        assert!(!c1.is_ws_mode());
        assert_eq!(c1.server_key, server_pub);

        // 2. Fallback Upgrade: websocket ALSO sends auth header + custom path and succeeds
        let c2 = DerpClient::connect(&node, &cli_priv, &cfg, true)
            .await
            .expect("authenticated WebSocket fallback must succeed");
        assert!(c2.is_ws_mode());
        assert_eq!(c2.server_key, server_pub);
        assert_eq!(seen_attempts.load(Ordering::SeqCst), 3);
        let _ = srv_task.await;
    }

    #[tokio::test]
    async fn auth_gated_derp_rejects_wrong_or_missing_key_with_401_403_without_ws_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for status_code in [401u16, 403u16] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let attempts = Arc::new(AtomicUsize::new(0));
            let attempts_c = attempts.clone();
            let srv_task = tokio::spawn(async move {
                let (mut tcp, _) = listener.accept().await.unwrap();
                attempts_c.fetch_add(1, Ordering::SeqCst);
                let mut hdr = Vec::new();
                let mut b = [0u8; 1];
                while tcp.read_exact(&mut b).await.is_ok() {
                    hdr.push(b[0]);
                    if hdr.len() >= 4 && &hdr[hdr.len() - 4..] == b"\r\n\r\n" {
                        break;
                    }
                }
                let reason = if status_code == 401 {
                    "Unauthorized"
                } else {
                    "Forbidden"
                };
                let resp = format!(
                    "HTTP/1.1 {status_code} {reason}\r\nConnection: close\r\n\r\n"
                );
                let _ = tcp.write_all(resp.as_bytes()).await;
            });

            let (cli_priv, _) = derive_deterministic_keys("auth-reject-cli");
            let mut cfg = DerpConfig::default();
            cfg.mode = DerpMode::Private;
            cfg.active_server = Some("auth-srv".into());
            cfg.servers.push(PrivateDerpServer {
                id: "auth-srv".into(),
                name: "Auth DERP".into(),
                derp_map_url: None,
                hostname: Some("127.0.0.1".into()),
                region_id: 906,
                derp_port: port,
                stun_port: 3478,
                ipv4: Some("127.0.0.1".into()),
                ipv6: None,
                cert_sha256: None,
                ca_pem_path: None,
                allow_private_ip: true,
                auth_key: Some("wrong-key".into()),
                auth_header: None,
                derp_path: None,
                client_cert_path: None,
                client_key_path: None,
            });
            let node = WireNode {
                name: "auth1a".into(),
                region_id: 906,
                host_name: "127.0.0.1".into(),
                cert_name: String::new(),
                ipv4: "127.0.0.1".into(),
                ipv6: "none".into(),
                stun_port: 0,
                derp_port: port as i64,
                insecure_for_tests: true,
            };

            let err = match DerpClient::connect(&node, &cli_priv, &cfg, true).await {
                Ok(_) => panic!("HTTP {status_code} MUST fail immediately"),
                Err(e) => e,
            };
            assert!(
                err.contains(&format!("HTTP {status_code}")) && err.contains("--derp-key"),
                "expected crisp HTTP {status_code} auth error, got: {err}"
            );
            assert!(
                !err.contains("wrong-key"),
                "error message must never echo auth_key: {err}"
            );
            assert!(
                !err.contains("WebSocket fallback"),
                "HTTP {status_code} must NOT fall back to WebSocket: {err}"
            );
            let _ = srv_task.await;
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                1,
                "HTTP {status_code} must stop after 1 attempt without blind WS fallback"
            );
        }
    }

    #[test]
    fn auth_key_never_sent_to_public_derp_or_embedded_in_tc_cbor() {
        let secret = "super-secret-omni-derp-key-99999";
        let srv = PrivateDerpServer {
            id: "omni".into(),
            name: "Omni DERP".into(),
            derp_map_url: None,
            hostname: Some("derp.omni-project.com".into()),
            region_id: 901,
            derp_port: 443,
            stun_port: 3478,
            ipv4: None,
            ipv6: None,
            cert_sha256: None,
            ca_pem_path: None,
            allow_private_ip: false,
            auth_key: Some(secret.into()),
            auth_header: Some("X-DERP-Key".into()),
            derp_path: Some("/relay/derp".into()),
            client_cert_path: None,
            client_key_path: None,
        };
        let mut cfg = DerpConfig::default();
        cfg.mode = DerpMode::Private;
        cfg.active_server = Some("omni".into());
        cfg.servers.push(srv.clone());

        // 1. Approved private DERP node gets custom auth_header (raw key) + custom path
        let priv_node = WireNode {
            host_name: "derp.omni-project.com".into(),
            ..Default::default()
        };
        let priv_opts = DerpClient::http_options_for_node(&priv_node, &cfg);
        assert_eq!(priv_opts.effective_path(), "/relay/derp");
        assert_eq!(
            priv_opts.auth_header,
            Some(("X-DERP-Key".to_string(), secret.to_string()))
        );

        // 1b. Default Authorization header formats as `Bearer <key>` (unless whitespace like `Basic ...`)
        let mut bearer_srv = srv.clone();
        bearer_srv.auth_header = None;
        assert_eq!(
            bearer_srv.formatted_auth_header(),
            Some(("Authorization".to_string(), format!("Bearer {secret}")))
        );
        bearer_srv.auth_key = Some("Basic dXNlcjpwYXNz".into());
        assert_eq!(
            bearer_srv.formatted_auth_header(),
            Some(("Authorization".to_string(), "Basic dXNlcjpwYXNz".to_string()))
        );

        // 2. Public Tailscale DERP host NEVER receives private auth_key or custom path!
        let pub_node = WireNode {
            host_name: "derp1.tailscale.com".into(),
            ..Default::default()
        };
        let pub_opts = DerpClient::http_options_for_node(&pub_node, &cfg);
        assert_eq!(pub_opts.effective_path(), "/derp");
        assert_eq!(pub_opts.auth_header, None);

        // Even in Public mode, auth_key is NEVER sent to any node
        let mut public_mode_cfg = cfg.clone();
        public_mode_cfg.mode = DerpMode::Public;
        assert_eq!(
            DerpClient::http_options_for_node(&priv_node, &public_mode_cfg).auth_header,
            None
        );

        // 3. tc... CBOR encoding NEVER embeds auth_key or custom auth headers!
        let (priv_k, psk) = derive_deterministic_keys("no-leak-cbor");
        let region = private_server_to_wire_region(&srv);
        let ci = WireConnInfo {
            server_public: x25519_public(&priv_k),
            server_disco_public: Some(x25519_public(
                &crate::cbor_wire::disco_private_for_node(&priv_k),
            )),
            preshared_key: psk.to_vec(),
            hybrid: false,
            regions: vec![region],
            region_id: 901,
        };
        let tc_addr = ci.encode_addr();
        assert!(!tc_addr.contains(secret));
        let serialized_ci = format!("{:?}", WireConnInfo::parse_addr(&tc_addr).unwrap());
        assert!(!serialized_ci.contains(secret));
        assert!(!serialized_ci.contains("X-DERP-Key"));

        // 4. Redacted JSON NEVER leaks raw auth_key
        let redacted = srv.redacted_json().to_string();
        assert!(!redacted.contains(secret));
        assert!(redacted.contains("\"has_auth_key\":true"));
    }

    #[test]
    fn split_brain_tc_addr_cannot_exfiltrate_private_derp_auth_key_or_use_weak_psk() {
        let mut cfg = DerpConfig::default();
        cfg.mode = DerpMode::Private;
        cfg.active_server = Some("omni".into());
        cfg.servers.push(PrivateDerpServer {
            id: "omni".into(),
            name: "Omni DERP".into(),
            derp_map_url: None,
            hostname: Some("derp.omni-project.com".into()),
            region_id: 901,
            derp_port: 443,
            stun_port: 3478,
            ipv4: Some("198.51.100.10".into()),
            ipv6: None,
            cert_sha256: None,
            ca_pem_path: None,
            allow_private_ip: false,
            auth_key: Some("secret-omni-key".into()),
            auth_header: None,
            derp_path: None,
            client_cert_path: None,
            client_key_path: None,
        });

        // 1. Crafted split-brain node claiming host_name=derp.omni-project.com + attacker IP/cert_name
        let evil_node = WireNode {
            name: "evil".into(),
            region_id: 901,
            host_name: "derp.omni-project.com".into(),
            cert_name: "attacker.example.com".into(),
            ipv4: "198.51.100.66".into(),
            ipv6: "none".into(),
            stun_port: 3478,
            derp_port: 8443,
            insecure_for_tests: false,
        };
        // resolve_effective_dial_target MUST ignore untrusted IP/port/cert_name and pin local config!
        let (dial_target, port, sni, _) = DerpClient::resolve_effective_dial_target(&evil_node, &cfg);
        assert_eq!(dial_target, "198.51.100.10");
        assert_eq!(port, 443);
        assert_eq!(sni, "derp.omni-project.com");

        // validate_dial_addr MUST explicitly reject split-brain cert_name / IP / port overrides
        let (priv_k, psk) = derive_deterministic_keys("split-brain-test");
        let evil_ci = WireConnInfo {
            server_public: x25519_public(&priv_k),
            server_disco_public: Some(x25519_public(
                &crate::cbor_wire::disco_private_for_node(&priv_k),
            )),
            preshared_key: psk.to_vec(),
            hybrid: false,
            regions: vec![WireRegion {
                region_id: 901,
                region_code: "omni".into(),
                region_name: "Omni".into(),
                nodes: vec![evil_node],
            }],
            region_id: 901,
        };
        assert!(validate_dial_addr(&evil_ci.encode_addr(), &cfg).is_err());

        // 2. Weak repeated-byte PSK in untrusted tc... MUST be rejected by validate_dial_addr
        let weak_ci = WireConnInfo {
            server_public: x25519_public(&priv_k),
            server_disco_public: Some(x25519_public(
                &crate::cbor_wire::disco_private_for_node(&priv_k),
            )),
            preshared_key: vec![0xaa; 32],
            hybrid: false,
            regions: vec![],
            region_id: 1,
        };
        assert!(validate_dial_addr(&weak_ci.encode_addr(), &DerpConfig::default()).is_err());
    }
}
