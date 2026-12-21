//! Tailcat Peer Allowlist, Default 5-Minute Pair-Once Exclusivity, Single-Controller
//! Enforcement, and Public / Private / Direct-Only DERP Configuration (ADR-0024).

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Default pairing window duration on `lattice up` / `lattice daemon start` (5 minutes).
pub const DEFAULT_PAIR_WINDOW_SECS: u64 = 300;
/// Default maximum concurrent remote controllers (strict single-controller exclusivity).
pub const DEFAULT_MAX_ACTIVE_CONTROLLERS: u32 = 1;

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn default_max_active_controllers() -> u32 {
    DEFAULT_MAX_ACTIVE_CONTROLLERS
}

/// Admission policy for inbound Tailcat client connections (`Server.AllowClient`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PeerAuthMode {
    /// Default paranoid mode: at most 1 peer can pair within the time-boxed pairing window;
    /// once paired (or once the window expires), no other peer is admitted.
    #[default]
    PairOnce,
    /// Multi-peer allowlist: multiple trusted UIs may be paired/authorized, while still
    /// enforcing `max_active_controllers` (default 1 active controller at a time).
    Allowlist,
    /// Legacy compatibility opt-in: any client knowing the `tc...` bearer string + PSK may
    /// connect. Forbidden under `work` and `lockdown` profiles.
    OpenBearer,
}

impl PeerAuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PairOnce => "pair_once",
            Self::Allowlist => "allowlist",
            Self::OpenBearer => "open_bearer",
        }
    }
}

/// An authorized remote UI / client identity pinned on this host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthorizedPeer {
    pub peer_id: String,
    pub label: String,
    /// Canonical `nodekey:<64-hex>` WireGuard public key of the client.
    pub tailcat_pubkey: String,
    /// Optional pinned SHA-256 fingerprint of the client's mTLS certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtls_cert_sha256: Option<String>,
    pub paired_at_unix: u64,
    #[serde(default)]
    pub last_seen_unix: u64,
    #[serde(default)]
    pub revoked: bool,
}

/// Persisted peer registry & pairing window state (`~/.config/lattice/tailcat/peers.json`, `0600`).
/// Read live by both Rust CLI/daemon and the embedded Tailcat engine (`Server.AllowClient`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerRegistry {
    #[serde(default = "default_schema_v1")]
    pub version: u32,
    #[serde(default)]
    pub mode: PeerAuthMode,
    #[serde(default = "default_max_active_controllers")]
    pub max_active_controllers: u32,
    /// Unix epoch timestamp until which an unpinned peer may auto-pair (0 = window closed).
    #[serde(default)]
    pub pair_window_until_unix: u64,
    #[serde(default)]
    pub peers: Vec<AuthorizedPeer>,
}

fn default_schema_v1() -> u32 {
    1
}

impl Default for PeerRegistry {
    fn default() -> Self {
        Self {
            version: 1,
            mode: PeerAuthMode::PairOnce,
            max_active_controllers: DEFAULT_MAX_ACTIVE_CONTROLLERS,
            pair_window_until_unix: 0,
            peers: Vec::new(),
        }
    }
}

pub fn tailcat_config_dir() -> PathBuf {
    lattice_core::platform::config_dir()
        .join("lattice")
        .join("tailcat")
}

pub fn peers_file_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LATTICE_TAILCAT_PEERS_FILE")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    tailcat_config_dir().join("peers.json")
}

pub fn client_key_file_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LATTICE_TAILCAT_CLIENT_KEY")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    tailcat_config_dir().join("client.json")
}

pub fn derp_config_file_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("LATTICE_TAILCAT_DERP_CONFIG")
        && !explicit.trim().is_empty()
    {
        return PathBuf::from(explicit.trim());
    }
    tailcat_config_dir().join("derp-config.json")
}

/// Validates and normalizes a `nodekey:<64-hex>` (or bare 64-hex) Tailcat public key.
pub fn normalize_node_pubkey(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let hex_part = if let Some(rest) = trimmed.strip_prefix("nodekey:") {
        rest
    } else if trimmed.contains(':') {
        return Err("invalid Tailcat public key (expected nodekey:<64-hex> or 64-char hex)".to_string());
    } else {
        trimmed
    };
    if hex_part.len() != 64 || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid Tailcat public key length/hex (expected 64 hex chars, got {})",
            hex_part.len()
        ));
    }
    let lower = hex_part.to_ascii_lowercase();
    if lower.bytes().all(|b| b == b'0') {
        return Err("all-zero Tailcat public key is invalid".to_string());
    }
    Ok(format!("nodekey:{lower}"))
}

pub fn normalize_sha256_fp(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .trim()
        .strip_prefix("sha256:")
        .or_else(|| raw.trim().strip_prefix("SHA256:"))
        .unwrap_or(raw.trim())
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid SHA-256 fingerprint (expected 64 hex characters)".to_string());
    }
    Ok(cleaned)
}

fn reject_symlink(path: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(format!("refusing to access symlinked file {}", path.display()));
    }
    Ok(())
}

fn write_private_json_atomic<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
    reject_symlink(path)?;
    if let Some(parent) = path.parent() {
        lattice_core::platform::ensure_private_dir(parent)
            .map_err(|e| format!("create private dir {}: {e}", parent.display()))?;
    }
    let mut payload = serde_json::to_vec_pretty(val).map_err(|e| format!("serialize json: {e}"))?;
    payload.push(b'\n');
    lattice_core::platform::write_private_atomic(path, &payload)
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

impl PeerRegistry {
    pub fn load_from(path: &Path) -> Result<Self, String> {
        reject_symlink(path)?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read peer registry {}: {e}", path.display()))?;
        let reg: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("parse peer registry {}: {e}", path.display()))?;
        Ok(reg)
    }

    pub fn load() -> Result<Self, String> {
        Self::load_from(&peers_file_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        write_private_json_atomic(path, self)
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&peers_file_path())
    }

    pub fn active_peer_count(&self) -> usize {
        self.peers.iter().filter(|p| !p.revoked).count()
    }

    pub fn is_pair_window_open_at(&self, now_secs: u64) -> bool {
        self.pair_window_until_unix > now_secs
    }

    pub fn open_pair_window(&mut self, window_secs: u64, allow_multi: bool) {
        self.mode = if allow_multi {
            PeerAuthMode::Allowlist
        } else {
            PeerAuthMode::PairOnce
        };
        if window_secs == 0 {
            self.pair_window_until_unix = 0;
        } else {
            self.pair_window_until_unix = now_unix_secs().saturating_add(window_secs);
        }
    }

    /// Configures default pairing behavior on `lattice up` / `lattice daemon start`:
    /// opens a 5-minute pairing window when no peer is paired yet (or when `force_window`
    /// is true), preserving existing paired peers without resetting allowlists.
    pub fn prepare_for_serve(
        &mut self,
        window_secs: u64,
        allow_multi: bool,
        max_active_controllers: u32,
        open_bearer: bool,
    ) {
        self.max_active_controllers = max_active_controllers.max(1);
        if open_bearer {
            self.mode = PeerAuthMode::OpenBearer;
            self.pair_window_until_unix = 0;
            return;
        }
        self.mode = if allow_multi {
            PeerAuthMode::Allowlist
        } else {
            PeerAuthMode::PairOnce
        };
        if window_secs > 0 && (allow_multi || self.active_peer_count() == 0) {
            self.pair_window_until_unix = now_unix_secs().saturating_add(window_secs);
        }
    }

    pub fn allow_peer(
        &mut self,
        pubkey_raw: &str,
        label: Option<&str>,
        mtls_cert_fp: Option<&str>,
    ) -> Result<AuthorizedPeer, String> {
        let pubkey = normalize_node_pubkey(pubkey_raw)?;
        let cert_fp = match mtls_cert_fp {
            Some(fp) if !fp.trim().is_empty() => Some(normalize_sha256_fp(fp)?),
            _ => None,
        };
        let now = now_unix_secs();
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|p| p.tailcat_pubkey == pubkey)
        {
            existing.revoked = false;
            if let Some(lbl) = label.map(str::trim).filter(|s| !s.is_empty()) {
                existing.label = lbl.to_string();
            }
            if cert_fp.is_some() {
                existing.mtls_cert_sha256 = cert_fp;
            }
            existing.last_seen_unix = now;
            if self.mode == PeerAuthMode::PairOnce {
                self.pair_window_until_unix = 0;
            }
            return Ok(existing.clone());
        }
        if self.mode == PeerAuthMode::PairOnce && self.active_peer_count() >= 1 {
            return Err(
                "pair_once mode allows at most 1 authorized peer; revoke the existing peer first or pass --allow-multi-pair"
                    .to_string(),
            );
        }
        let short = &pubkey["nodekey:".len().."nodekey:".len() + 12];
        let peer_id = format!("peer-{short}");
        let peer = AuthorizedPeer {
            peer_id,
            label: label
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("paired-ui")
                .to_string(),
            tailcat_pubkey: pubkey,
            mtls_cert_sha256: cert_fp,
            paired_at_unix: now,
            last_seen_unix: now,
            revoked: false,
        };
        self.peers.push(peer.clone());
        if self.mode == PeerAuthMode::PairOnce {
            self.pair_window_until_unix = 0;
        }
        Ok(peer)
    }

    /// Revokes matching peer(s) by `peer_id`, `tailcat_pubkey`, `label`, or `"all"`.
    /// Returns the number of peers revoked.
    pub fn revoke(&mut self, selector: &str) -> usize {
        let sel = selector.trim();
        let mut count = 0usize;
        if sel.eq_ignore_ascii_case("all") {
            for p in &mut self.peers {
                if !p.revoked {
                    p.revoked = true;
                    count += 1;
                }
            }
            self.pair_window_until_unix = 0;
            return count;
        }
        let normalized_key = normalize_node_pubkey(sel).ok();
        for p in &mut self.peers {
            if p.revoked {
                continue;
            }
            let matches = p.peer_id == sel
                || p.label.eq_ignore_ascii_case(sel)
                || normalized_key
                    .as_deref()
                    .is_some_and(|nk| nk == p.tailcat_pubkey);
            if matches {
                p.revoked = true;
                count += 1;
            }
        }
        count
    }

    pub fn close_pair_window(&mut self) {
        self.pair_window_until_unix = 0;
    }
}

// ============================================================================
// DERP Relay Mode & Private DERP Server Registry (Workstream 5 / ADR-0024)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DerpMode {
    /// Use Tailscale public DERP relays (`tailcat.dev/derpmap.json`). Forbidden in `work`/`lockdown`.
    #[default]
    Public,
    /// Use ONLY locally configured private DERP server(s). Hard-fails if none configured;
    /// forbids contacting `tailcat.dev` or unapproved embedded DERP nodes.
    Private,
    /// Prefer locally configured private DERP server(s), allowing fallback to public DERP.
    Hybrid,
    /// Direct UDP / LAN only — disable all DERP relay connections.
    Off,
}

impl DerpMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "public" => Ok(Self::Public),
            "private" => Ok(Self::Private),
            "hybrid" => Ok(Self::Hybrid),
            "off" | "none" | "direct" => Ok(Self::Off),
            other => Err(format!(
                "invalid DERP mode '{other}' (expected public, private, hybrid, or off)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Hybrid => "hybrid",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrivateDerpServer {
    pub id: String,
    pub name: String,
    /// Either a custom HTTPS DERP map JSON URL (e.g. `https://derp.corp.example/derpmap.json`)
    /// OR a direct DERP node hostname below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derp_map_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default = "default_private_region_id")]
    pub region_id: u32,
    #[serde(default = "default_derp_port")]
    pub derp_port: u16,
    #[serde(default = "default_stun_port")]
    pub stun_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv4: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipv6: Option<String>,
    /// Optional SHA-256 TLS certificate pin (64-hex) for this private DERP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_sha256: Option<String>,
    /// Optional path to a private CA PEM file verifying this private DERP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem_path: Option<String>,
    /// Local-only opt-in to permit RFC1918/ULA private IPs for corporate internal DERP servers.
    /// Loopback (`127.0.0.0/8`, `::1`), link-local, and cloud IMDS (`169.254.169.254`, etc.)
    /// remain UNCONDITIONALLY BLOCKED even when this is true!
    #[serde(default)]
    pub allow_private_ip: bool,
    /// Optional secret access key sent ONLY to this approved private DERP server (never logged,
    /// never embedded into `tc...` CBOR, never sent to public Tailscale DERP hosts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_key: Option<String>,
    /// Optional HTTP header name for `auth_key` (default: `"Authorization"`, formatted as
    /// `"Bearer <key>"` unless `auth_key` already contains whitespace like `"Basic ..."`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_header: Option<String>,
    /// Optional HTTP upgrade path (default: `"/derp"`; must start with `'/'`, no whitespace/CRLF).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derp_path: Option<String>,
    /// Optional client certificate PEM path for mTLS authentication to this private DERP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert_path: Option<String>,
    /// Optional client private key PEM path for mTLS authentication to this private DERP server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key_path: Option<String>,
}

fn default_private_region_id() -> u32 {
    901
}
fn default_derp_port() -> u16 {
    443
}
fn default_stun_port() -> u16 {
    3478
}

/// Checks whether an IP address is ALWAYS forbidden for DERP (loopback, unspecified,
/// link-local, cloud metadata IMDS, multicast, CGNAT/Alibaba IMDS) even when
/// `allow_private_ip` is enabled for a corporate RFC1918 DERP server.
pub fn is_unconditionally_blocked_derp_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT + Alibaba IMDS 100.100.100.200
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (seg[0] == 0xfd00 && seg[1] == 0x0ec2) // AWS IPv6 IMDS fd00:ec2::/32
        }
    }
}

impl PrivateDerpServer {
    pub fn validate(&self) -> Result<(), String> {
        let id = self.id.trim();
        if id.is_empty()
            || id.len() > 64
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err("private DERP server id must be 1..64 ASCII [A-Za-z0-9_-] chars".to_string());
        }
        let has_url = self
            .derp_map_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let has_host = self
            .hostname
            .as_deref()
            .is_some_and(|h| !h.trim().is_empty());
        if !has_url && !has_host {
            return Err("private DERP server requires either derp_map_url or hostname".to_string());
        }
        if let Some(ref url) = self.derp_map_url {
            let u = url.trim();
            let u_lower = u.to_ascii_lowercase();
            if !u_lower.starts_with("https://") {
                return Err("private DERP map URL must use https://".to_string());
            }
            if u.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                return Err("private DERP map URL cannot contain whitespace or control characters".to_string());
            }
            for forbidden in [
                "localhost",
                "127.0.0.1",
                "[::1]",
                "0.0.0.0",
                "169.254.",
                "100.100.100.200",
                "fd00:ec2:",
                "metadata.google.internal",
            ] {
                if u_lower.contains(forbidden) {
                    return Err(format!(
                        "private DERP map URL cannot target loopback or metadata host ('{forbidden}')"
                    ));
                }
            }
        }
        if let Some(ref host) = self.hostname {
            let h = host.trim().to_ascii_lowercase();
            if h.is_empty()
                || h.contains('%')
                || h.contains('/')
                || h.contains(char::is_whitespace)
                || h == "localhost"
                || h.ends_with(".localhost")
                || h == "metadata.google.internal"
            {
                return Err(format!("private DERP hostname '{host}' is blocked or invalid"));
            }
            if let Ok(ip) = h.trim_matches(['[', ']']).parse::<IpAddr>() {
                if is_unconditionally_blocked_derp_ip(ip) {
                    return Err(format!(
                        "private DERP IP '{ip}' is unconditionally blocked (loopback/link-local/IMDS)"
                    ));
                }
            }
        }
        for (label, raw_ip) in [("ipv4", &self.ipv4), ("ipv6", &self.ipv6)] {
            if let Some(ip_str) = raw_ip.as_deref().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none")) {
                let ip: IpAddr = ip_str
                    .parse()
                    .map_err(|_| format!("invalid private DERP {label} '{ip_str}'"))?;
                if is_unconditionally_blocked_derp_ip(ip) {
                    return Err(format!(
                        "private DERP {label} '{ip}' is unconditionally blocked (loopback/link-local/IMDS)"
                    ));
                }
            }
        }
        if let Some(ref pin) = self.cert_sha256
            && !pin.trim().is_empty()
        {
            let _ = normalize_sha256_fp(pin)?;
        }
        if self.derp_port == 0 {
            return Err("private DERP port must be 1..65535".to_string());
        }
        if self.region_id == 0 {
            return Err("private DERP region_id must be >= 1".to_string());
        }
        if let Some(ref key) = self.auth_key
            && (key.contains('\r') || key.contains('\n') || key.contains('\0'))
        {
            return Err("private DERP auth_key cannot contain CR, LF, or NUL".to_string());
        }
        if let Some(ref hdr) = self.auth_header {
            let h = hdr.trim();
            if h.is_empty()
                || h.len() > 128
                || !h.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || matches!(
                            b,
                            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-'
                                | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
                        )
                })
            {
                return Err(format!("invalid private DERP auth_header '{hdr}'"));
            }
        }
        if let Some(ref path) = self.derp_path {
            let p = path.trim();
            if !p.starts_with('/')
                || p.len() > 256
                || p.bytes().any(|b| b <= 0x20 || b == 0x7f)
            {
                return Err(format!(
                    "invalid private DERP derp_path '{path}' (must start with '/' and contain no whitespace or control chars)"
                ));
            }
        }
        let has_ccert = self
            .client_cert_path
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_ckey = self
            .client_key_path
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if has_ccert != has_ckey {
            return Err(
                "private DERP client_cert_path and client_key_path must both be provided together"
                    .to_string(),
            );
        }
        Ok(())
    }

    /// Effective HTTP upgrade path (defaults to `"/derp"`).
    pub fn effective_derp_path(&self) -> &str {
        self.derp_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("/derp")
    }

    /// Returns `(header_name, header_value)` when `auth_key` is configured.
    /// Defaults to `Authorization: Bearer <key>` unless `auth_key` already contains whitespace
    /// (e.g. `Basic ...` or `Bearer ...`) or a custom `auth_header` is set.
    pub fn formatted_auth_header(&self) -> Option<(String, String)> {
        let key = self.auth_key.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        let header_name = self
            .auth_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Authorization")
            .to_string();
        let header_value = if header_name.eq_ignore_ascii_case("authorization")
            && !key.chars().any(char::is_whitespace)
        {
            format!("Bearer {key}")
        } else {
            key.to_string()
        };
        Some((header_name, header_value))
    }

    /// Safe JSON representation for CLI/UI responses that NEVER exposes the raw `auth_key`.
    pub fn redacted_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "derp_map_url": self.derp_map_url,
            "hostname": self.hostname,
            "region_id": self.region_id,
            "derp_port": self.derp_port,
            "stun_port": self.stun_port,
            "ipv4": self.ipv4,
            "ipv6": self.ipv6,
            "cert_sha256": self.cert_sha256,
            "ca_pem_path": self.ca_pem_path,
            "allow_private_ip": self.allow_private_ip,
            "has_auth_key": self.auth_key.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "auth_header": self.auth_header,
            "derp_path": self.derp_path,
            "client_cert_path": self.client_cert_path,
            "client_key_path": self.client_key_path,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DerpConfig {
    #[serde(default = "default_schema_v1")]
    pub version: u32,
    #[serde(default)]
    pub mode: DerpMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_server: Option<String>,
    #[serde(default)]
    pub servers: Vec<PrivateDerpServer>,
}

impl Default for DerpConfig {
    fn default() -> Self {
        Self {
            version: 1,
            mode: DerpMode::Public,
            active_server: None,
            servers: Vec::new(),
        }
    }
}

impl DerpConfig {
    pub fn load_from(path: &Path) -> Result<Self, String> {
        reject_symlink(path)?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("read DERP config {}: {e}", path.display()))?;
        serde_json::from_str(&raw).map_err(|e| format!("parse DERP config {}: {e}", path.display()))
    }

    pub fn load() -> Result<Self, String> {
        let mut cfg = Self::load_from(&derp_config_file_path())?;
        if let Ok(raw_mode) = std::env::var("LATTICE_TAILCAT_DERP_MODE")
            && !raw_mode.trim().is_empty()
        {
            cfg.mode = DerpMode::parse(&raw_mode)?;
        }
        if let Ok(raw_srv) = std::env::var("LATTICE_TAILCAT_DERP_SERVER")
            && !raw_srv.trim().is_empty()
        {
            cfg.active_server = Some(raw_srv.trim().to_string());
        }
        if let Ok(raw_key) = std::env::var("LATTICE_TAILCAT_DERP_KEY")
            && !raw_key.trim().is_empty()
            && cfg.mode != DerpMode::Public
        {
            let clean_key = raw_key.trim();
            if clean_key.contains(['\r', '\n', '\0']) {
                return Err("LATTICE_TAILCAT_DERP_KEY cannot contain CR, LF, or NUL".to_string());
            }
            if let Some(ref tid) = cfg.active_server.clone() {
                if let Some(srv) = cfg
                    .servers
                    .iter_mut()
                    .find(|s| s.id == *tid || s.name.eq_ignore_ascii_case(tid))
                {
                    srv.auth_key = Some(clean_key.to_string());
                }
            } else if cfg.servers.len() == 1 {
                cfg.servers[0].auth_key = Some(clean_key.to_string());
            }
        }
        Ok(cfg)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        write_private_json_atomic(path, self)
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&derp_config_file_path())
    }

    pub fn active_private_server(&self) -> Option<&PrivateDerpServer> {
        if let Some(ref active) = self.active_server
            && !active.trim().is_empty()
        {
            let target = active.trim();
            return self
                .servers
                .iter()
                .find(|s| s.id == target || s.name.eq_ignore_ascii_case(target));
        }
        self.servers.first()
    }

    pub fn upsert_server(&mut self, mut srv: PrivateDerpServer) -> Result<PrivateDerpServer, String> {
        if let Some(ref pin) = srv.cert_sha256
            && !pin.trim().is_empty()
        {
            srv.cert_sha256 = Some(normalize_sha256_fp(pin)?);
        }
        srv.validate()?;
        if let Some(slot) = self.servers.iter_mut().find(|s| s.id == srv.id) {
            *slot = srv.clone();
        } else {
            self.servers.push(srv.clone());
        }
        if self.active_server.is_none() {
            self.active_server = Some(srv.id.clone());
        }
        Ok(srv)
    }

    /// Resolves a single-flag `--derp <url|host[:port]|saved-name>` (alias `--tailcat-hosted`)
    /// specification into a validated `PrivateDerpServer`, upserting it into `self.servers`.
    ///
    /// - If `spec` matches an existing saved server by `id` or `name`, selects it (updating
    ///   `ca_pem_path` / `cert_sha256` if explicitly supplied).
    /// - Otherwise parses `https://host[:port][/derpmap.json]` or `host[:port]` (default port
    ///   `443`), rejects `http://` and loopback/link-local/IMDS addresses, and upserts it.
    pub fn upsert_from_cli_spec(
        &mut self,
        spec: &str,
        ca_pem_path: Option<&Path>,
        cert_sha256: Option<&str>,
    ) -> Result<PrivateDerpServer, String> {
        self.upsert_from_cli_spec_with_auth(spec, ca_pem_path, cert_sha256, None, None, None, None, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_from_cli_spec_with_auth(
        &mut self,
        spec: &str,
        ca_pem_path: Option<&Path>,
        cert_sha256: Option<&str>,
        auth_key: Option<&str>,
        auth_header: Option<&str>,
        derp_path: Option<&str>,
        client_cert_path: Option<&Path>,
        client_key_path: Option<&Path>,
    ) -> Result<PrivateDerpServer, String> {
        let raw = spec.trim();
        if raw.is_empty() {
            return Err("--derp endpoint cannot be empty".to_string());
        }

        let resolve_regular_file = |p: &Path, label: &str| -> Result<String, String> {
            reject_symlink(p)?;
            let meta = fs::symlink_metadata(p)
                .map_err(|e| format!("cannot stat {label} '{}': {e}", p.display()))?;
            if !meta.file_type().is_file() {
                return Err(format!("{label} '{}' is not a regular file", p.display()));
            }
            let canon = fs::canonicalize(p)
                .map_err(|e| format!("cannot resolve {label} '{}': {e}", p.display()))?;
            Ok(canon.display().to_string())
        };

        let resolved_ca: Option<String> = match ca_pem_path {
            Some(p) => Some(resolve_regular_file(p, "--derp-ca")?),
            None => None,
        };
        let resolved_ccert: Option<String> = match client_cert_path {
            Some(p) => Some(resolve_regular_file(p, "--client-cert")?),
            None => None,
        };
        let resolved_ckey: Option<String> = match client_key_path {
            Some(p) => Some(resolve_regular_file(p, "--client-key")?),
            None => None,
        };
        let resolved_pin: Option<String> = match cert_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pin) => Some(normalize_sha256_fp(pin)?),
            None => None,
        };
        let resolved_auth_key: Option<String> = auth_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let resolved_auth_hdr: Option<String> = auth_header
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let resolved_derp_path: Option<String> = derp_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // 1. Match existing saved server by id or name first.
        if let Some(existing) = self
            .servers
            .iter()
            .find(|s| s.id == raw || s.name.eq_ignore_ascii_case(raw))
            .cloned()
        {
            let mut updated = existing;
            if let Some(ca) = resolved_ca {
                updated.ca_pem_path = Some(ca);
            }
            if let Some(pin) = resolved_pin {
                updated.cert_sha256 = Some(pin);
            }
            if let Some(ak) = resolved_auth_key {
                updated.auth_key = Some(ak);
            }
            if let Some(ah) = resolved_auth_hdr {
                updated.auth_header = Some(ah);
            }
            if let Some(dp) = resolved_derp_path {
                updated.derp_path = Some(dp);
            }
            if let Some(cc) = resolved_ccert {
                updated.client_cert_path = Some(cc);
            }
            if let Some(ck) = resolved_ckey {
                updated.client_key_path = Some(ck);
            }
            return self.upsert_server(updated);
        }

        // 2. Parse URL or host[:port].
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with("http://") {
            return Err("custom --derp URL must use https:// (plaintext http:// is rejected)".to_string());
        }
        let (is_https_url, authority, path_part) = if lower.starts_with("https://") {
            let after_scheme = &raw["https://".len()..];
            let (auth, path) = match after_scheme.find('/') {
                Some(idx) => (&after_scheme[..idx], &after_scheme[idx..]),
                None => (after_scheme, ""),
            };
            (true, auth.trim(), path.trim())
        } else if raw.contains("://") {
            return Err(format!("unsupported --derp URL scheme in '{raw}' (use https:// or host[:port])"));
        } else {
            let (auth, path) = match raw.find('/') {
                Some(idx) => (&raw[..idx], &raw[idx..]),
                None => (raw, ""),
            };
            (false, auth.trim(), path.trim())
        };

        if authority.is_empty() || authority.contains('@') {
            return Err(format!("invalid --derp host/URL '{raw}'"));
        }

        let (host, port): (String, u16) = if authority.starts_with('[') {
            let close = authority
                .find(']')
                .ok_or_else(|| format!("malformed IPv6 --derp address '{raw}'"))?;
            let h = authority[1..close].trim().to_string();
            let rest = &authority[close + 1..];
            let p = if rest.is_empty() {
                443
            } else if let Some(port_s) = rest.strip_prefix(':') {
                port_s
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in --derp '{raw}'"))?
            } else {
                return Err(format!("invalid IPv6 --derp address '{raw}'"));
            };
            (h, p)
        } else if let Some((h, port_s)) = authority.rsplit_once(':') {
            // Distinguish IPv6 bare literal (multiple ':') from host:port.
            if h.contains(':') {
                (authority.to_string(), 443)
            } else {
                let p = port_s
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in --derp '{raw}'"))?;
                (h.trim().to_string(), p)
            }
        } else {
            (authority.to_string(), 443)
        };

        if host.is_empty() {
            return Err(format!("missing host in --derp '{raw}'"));
        }

        let clean_path = path_part.split('?').next().unwrap_or("");
        let is_derp_map = is_https_url && clean_path.to_ascii_lowercase().ends_with(".json");
        let derp_map_url = if is_derp_map {
            Some(raw.to_string())
        } else {
            None
        };

        let mut ipv4: Option<String> = None;
        let mut ipv6: Option<String> = None;
        let mut allow_private_ip = false;
        if let Ok(ip) = host.parse::<IpAddr>() {
            match ip {
                IpAddr::V4(v4) => {
                    ipv4 = Some(v4.to_string());
                    let o = v4.octets();
                    if o[0] == 10
                        || (o[0] == 172 && (16..=31).contains(&o[1]))
                        || (o[0] == 192 && o[1] == 168)
                    {
                        allow_private_ip = true;
                    }
                }
                IpAddr::V6(v6) => {
                    ipv6 = Some(v6.to_string());
                    if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                        allow_private_ip = true;
                    }
                }
            }
        }

        let slug_base = if port == 443 {
            host.clone()
        } else {
            format!("{host}-{port}")
        };
        let mut id: String = slug_base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        while id.contains("--") {
            id = id.replace("--", "-");
        }
        id = id.trim_matches('-').chars().take(64).collect();
        if id.is_empty() {
            id = "custom-derp".to_string();
        }

        let display_name = if port == 443 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };

        // Preserve any existing CA/pin/auth/path/mTLS fields on the same upserted server if not overridden on this invocation.
        let prev = self.servers.iter().find(|s| s.id == id);
        let url_custom_path = if !is_derp_map && !clean_path.is_empty() && clean_path != "/" {
            Some(clean_path.to_string())
        } else {
            None
        };
        let srv = PrivateDerpServer {
            id: id.clone(),
            name: prev.map(|p| p.name.clone()).unwrap_or(display_name),
            derp_map_url,
            hostname: Some(host),
            region_id: prev.map(|p| p.region_id).unwrap_or(901),
            derp_port: port,
            stun_port: prev.map(|p| p.stun_port).unwrap_or(3478),
            ipv4,
            ipv6,
            cert_sha256: resolved_pin.or_else(|| prev.and_then(|p| p.cert_sha256.clone())),
            ca_pem_path: resolved_ca.or_else(|| prev.and_then(|p| p.ca_pem_path.clone())),
            allow_private_ip: allow_private_ip || prev.is_some_and(|p| p.allow_private_ip),
            auth_key: resolved_auth_key.or_else(|| prev.and_then(|p| p.auth_key.clone())),
            auth_header: resolved_auth_hdr.or_else(|| prev.and_then(|p| p.auth_header.clone())),
            derp_path: resolved_derp_path
                .or(url_custom_path)
                .or_else(|| prev.and_then(|p| p.derp_path.clone())),
            client_cert_path: resolved_ccert
                .or_else(|| prev.and_then(|p| p.client_cert_path.clone())),
            client_key_path: resolved_ckey
                .or_else(|| prev.and_then(|p| p.client_key_path.clone())),
        };
        self.upsert_server(srv)
    }

    pub fn remove_server(&mut self, id_or_name: &str) -> bool {
        let before = self.servers.len();
        self.servers
            .retain(|s| s.id != id_or_name && !s.name.eq_ignore_ascii_case(id_or_name));
        let removed = self.servers.len() != before;
        if removed
            && self
                .active_server
                .as_deref()
                .is_some_and(|a| !self.servers.iter().any(|s| s.id == a))
        {
            self.active_server = self.servers.first().map(|s| s.id.clone());
        }
        removed
    }

    /// Validates that the selected DERP mode is executable (fails closed if `Private`
    /// has no private DERP server configured or if an explicitly named `active_server` is unknown).
    pub fn validate_effective(&self) -> Result<(), String> {
        if let Some(ref active) = self.active_server
            && !active.trim().is_empty()
            && self.active_private_server().is_none()
        {
            return Err(format!(
                "configured private DERP server '{}' was not found in derp-config.json",
                active.trim()
            ));
        }
        if self.mode == DerpMode::Private && self.active_private_server().is_none() {
            return Err(
                "DERP mode is set to 'private' but no private DERP server is configured. Add one via `lattice tailcat derp add <name> --host <hostname>` (or --url <https://...>) or in Web UI -> Tailcat settings."
                    .to_string(),
            );
        }
        for s in &self.servers {
            s.validate()?;
        }
        Ok(())
    }
}

/// Parses a human duration like `"5m"`, `"300s"`, `"2h"`, `"0"`, or `"300"` (seconds).
pub fn parse_duration_secs(raw: &str) -> Result<u64, String> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "0" || s == "off" || s == "none" {
        return Ok(0);
    }
    if let Ok(secs) = s.parse::<u64>() {
        return Ok(secs);
    }
    let (num_str, mult) = if let Some(v) = s.strip_suffix('s') {
        (v, 1u64)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60u64)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3600u64)
    } else if let Some(v) = s.strip_suffix('d') {
        (v, 86_400u64)
    } else {
        return Err(format!(
            "invalid duration '{raw}' (expected e.g. 5m, 300s, 2h, or 0)"
        ));
    };
    let n: u64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("invalid duration '{raw}'"))?;
    n.checked_mul(mult)
        .ok_or_else(|| format!("duration '{raw}' overflows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_once_enforces_single_peer_and_closes_window() {
        let mut reg = PeerRegistry::default();
        reg.prepare_for_serve(DEFAULT_PAIR_WINDOW_SECS, false, 1, false);
        assert_eq!(reg.mode, PeerAuthMode::PairOnce);
        assert_eq!(reg.max_active_controllers, 1);
        assert!(reg.pair_window_until_unix > 0);

        let k1 = "nodekey:1111111111111111111111111111111111111111111111111111111111111111";
        let k2 = "nodekey:2222222222222222222222222222222222222222222222222222222222222222";
        reg.allow_peer(k1, Some("work-ui"), None).unwrap();
        assert_eq!(reg.pair_window_until_unix, 0, "pair window must close immediately after 1st peer");
        assert!(reg.allow_peer(k2, Some("second-ui"), None).is_err(), "pair_once must reject 2nd peer");

        assert_eq!(reg.revoke("work-ui"), 1);
        assert_eq!(reg.active_peer_count(), 0);
        reg.allow_peer(k2, Some("replacement-ui"), None).unwrap();
        assert_eq!(reg.active_peer_count(), 1);
    }

    #[test]
    fn private_derp_fails_closed_without_server_and_blocks_imds() {
        let mut cfg = DerpConfig {
            mode: DerpMode::Private,
            ..Default::default()
        };
        assert!(cfg.validate_effective().is_err());

        let bad_imds = PrivateDerpServer {
            id: "bad".into(),
            name: "Bad".into(),
            derp_map_url: None,
            hostname: Some("derp.corp.internal".into()),
            region_id: 901,
            derp_port: 443,
            stun_port: 3478,
            ipv4: Some("169.254.169.254".into()),
            ipv6: None,
            cert_sha256: None,
            ca_pem_path: None,
            allow_private_ip: true,
            auth_key: None,
            auth_header: None,
            derp_path: None,
            client_cert_path: None,
            client_key_path: None,
        };
        assert!(bad_imds.validate().is_err());

        let good_corp = PrivateDerpServer {
            id: "corp-us".into(),
            name: "Corp US".into(),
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
        };
        cfg.upsert_server(good_corp).unwrap();
        assert!(cfg.validate_effective().is_ok());

        // Explicitly selecting a non-existent private DERP server MUST fail closed
        cfg.active_server = Some("nonexistent-derp".into());
        assert!(cfg.active_private_server().is_none());
        assert!(cfg.validate_effective().is_err());
    }

    #[test]
    fn parse_duration_handles_units() {
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("45s").unwrap(), 45);
        assert_eq!(parse_duration_secs("0").unwrap(), 0);
    }

    #[test]
    fn upsert_from_cli_spec_parses_urls_host_port_derpmap_and_blocks_unsafe_targets() {
        let mut cfg = DerpConfig::default();

        // 1. HTTPS URL with explicit port
        let s1 = cfg
            .upsert_from_cli_spec("https://derp.example.com:8443", None, None)
            .unwrap();
        assert_eq!(s1.id, "derp-example-com-8443");
        assert_eq!(s1.hostname.as_deref(), Some("derp.example.com"));
        assert_eq!(s1.derp_port, 8443);
        assert!(s1.derp_map_url.is_none());

        // 2. Bare host defaults to port 443
        let s2 = cfg
            .upsert_from_cli_spec("relay.acme.test", None, None)
            .unwrap();
        assert_eq!(s2.derp_port, 443);
        assert_eq!(s2.hostname.as_deref(), Some("relay.acme.test"));

        // 3. /derpmap.json URL populates derp_map_url
        let s3 = cfg
            .upsert_from_cli_spec("https://derp.example.com:8443/derpmap.json", None, None)
            .unwrap();
        assert_eq!(
            s3.derp_map_url.as_deref(),
            Some("https://derp.example.com:8443/derpmap.json")
        );

        // 4. Public IPv4 populates ipv4 + hostname
        let pin = "a".repeat(64);
        let s4 = cfg
            .upsert_from_cli_spec("3.235.68.158:8443", None, Some(&pin))
            .unwrap();
        assert_eq!(s4.ipv4.as_deref(), Some("3.235.68.158"));
        assert_eq!(s4.derp_port, 8443);
        assert_eq!(s4.cert_sha256.as_deref(), Some(pin.as_str()));

        // 5. Lookup by saved id returns the saved server cleanly
        let found = cfg.upsert_from_cli_spec(&s4.id, None, None).unwrap();
        assert_eq!(found.id, s4.id);
        assert_eq!(found.cert_sha256.as_deref(), Some(pin.as_str()));

        // 6. Plaintext http:// and loopback / IMDS are rejected
        assert!(cfg.upsert_from_cli_spec("http://derp.example.com:8443", None, None).is_err());
        assert!(cfg.upsert_from_cli_spec("https://127.0.0.1:8443", None, None).is_err());
        assert!(cfg.upsert_from_cli_spec("https://169.254.169.254:443", None, None).is_err());
    }
}
