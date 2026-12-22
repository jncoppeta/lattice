//! Pure-Rust Userspace IPv6/TCP Stack (`smoltcp 0.14.0`) + WireGuard + DERP v2 + Direct UDP Engine.
//!
//! Replaces Go's `gvisor.dev/gvisor` netstack and `tailscale.com/wgengine` completely:
//! - **Zero root / admin privileges** and **zero OS TUN device** (`smoltcp` runs 100% in userspace).
//! - **Defense-in-depth port filtering**: Server drops TCP SYNs to any unlisted port before
//!   accepting; Client drops all inbound TCP SYNs (outbound-only).
//! - **TCP half-close & clean FIN drain**: propagates `CloseWrite` (`socket.close()`) cleanly.
//! - **PeerRegistry authorization + 5m pair-once + single-controller lock + live revocation**.
//! - **Direct UDP hole-punching** via STUN + Disco `CallMeMaybe`/`Ping`/`Pong` with automatic
//!   fallback to public or self-hosted DERP relays.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant, SystemTime, UNIX_EPOCH};

use smoltcp::iface::{Config as IfaceConfig, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket as TcpSocket, SocketBuffer as TcpSocketBuffer, State as TcpState};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv6Address};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, oneshot};

use crate::cbor_wire::{
    WireConnInfo, WireRegion, disco_private_for_node, encode_meow_ping, encode_meowed,
    format_nodekey, is_meow_packet, is_meowed_packet, parse_meow_ping, tc_addr_for_key,
    x25519_public,
};
use crate::derp::{DerpClient, DerpEvent, DerpReader, DerpWriter};
use crate::disco::{
    DiscoMessage, MAX_CALL_ME_MAYBE_ENDPOINTS, is_disco_packet, open_disco_packet,
    probe_stun_endpoint, seal_disco_packet,
};
use crate::peers::{DerpConfig, PeerRegistry};
use crate::wireguard::{
    WG_TYPE_DATA, WG_TYPE_INITIATION, WG_TYPE_RESPONSE, WgPeerTunnel, peek_initiation_sender_pubkey,
};

const TUNNEL_MTU: usize = 1280;
const TCP_BUF_SIZE: usize = 256 * 1024;
const MAX_CONCURRENT_PEERS: usize = 64;
const MAX_LISTEN_BACKLOG_PER_PORT: usize = 32;
const MAX_ACTIVE_CONNS: usize = 512;
const MAX_PENDING_WRITE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PKT_QUEUE: usize = 4096;
const DERP_RX_CHANNEL_CAP: usize = 512;
const UDP_RX_CHANNEL_CAP: usize = 512;
const MAX_PENDING_MEOW_PEERS: usize = 64;
const PENDING_MEOW_TTL_SECS: u64 = 20;
const DIRECT_PATH_GRACE_SECS: u64 = 15;
const CALL_ME_MAYBE_MIN_INTERVAL_SECS: u64 = 2;
const DISCO_PING_CHALLENGE_CAP: usize = 64;
const DISCO_PING_CHALLENGE_TTL_SECS: u64 = 10;
const DERP_DISCO_RATE_WINDOW_SECS: u64 = 10;
const DERP_DISCO_MAX_BURST: u32 = 8;
const DERP_LIVENESS_DEAD_SECS: u64 = 75;
const HANDSHAKE_RATE_WINDOW_SECS: u64 = 10;
const HANDSHAKE_RATE_MAX_BURST: u32 = 12;
const HANDSHAKE_RATE_TABLE_CAP: usize = 1024;

/// Returns `true` when strict DERP relay-only privacy mode (`LATTICE_TAILCAT_RELAY_ONLY=1`)
/// is enabled (disables STUN, UDP hole-punching, and `CallMeMaybe` peer IP disclosure).
pub fn relay_only_from_env() -> bool {
    std::env::var("LATTICE_TAILCAT_RELAY_ONLY")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn random_nonce<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut out);
    out
}

fn jitter_ms(max_ms: u64) -> u64 {
    if max_ms == 0 {
        return 0;
    }
    let raw = u16::from_le_bytes(random_nonce::<2>()) as u64;
    raw % max_ms
}

/// Bounded per-source sliding-window rate limiter guarding expensive Curve25519 ECDH
/// handshakes and `MeowPing` lookups against DERP/UDP flood DoS.
///
/// Known authorized peers use a separate priority table so an attacker flooding 1,024+
/// random unknown Curve25519 keys on a public DERP relay can NEVER lock out legitimate peers.
struct HandshakeRateLimiter {
    unknown_entries: HashMap<[u8; 32], (StdInstant, u32)>,
    known_entries: HashMap<[u8; 32], (StdInstant, u32)>,
}

impl HandshakeRateLimiter {
    fn new() -> Self {
        Self {
            unknown_entries: HashMap::new(),
            known_entries: HashMap::new(),
        }
    }

    fn key_for_udp(addr: SocketAddr) -> [u8; 32] {
        let mut k = [0u8; 32];
        k[0] = 0xff; // domain-separate UDP IPs from 32-byte node pubkeys
        match addr.ip() {
            IpAddr::V4(v4) => k[1..5].copy_from_slice(&v4.octets()),
            IpAddr::V6(v6) => k[1..17].copy_from_slice(&v6.octets()),
        }
        k
    }

    #[cfg(test)]
    fn allow(&mut self, key: [u8; 32]) -> bool {
        self.allow_with_priority(key, false)
    }

    fn allow_with_priority(&mut self, key: [u8; 32], is_known_authorized: bool) -> bool {
        let now = StdInstant::now();
        let window = Duration::from_secs(HANDSHAKE_RATE_WINDOW_SECS);
        let (table, cap, max_burst) = if is_known_authorized {
            (
                &mut self.known_entries,
                MAX_CONCURRENT_PEERS * 2,
                HANDSHAKE_RATE_MAX_BURST * 2,
            )
        } else {
            (
                &mut self.unknown_entries,
                HANDSHAKE_RATE_TABLE_CAP,
                HANDSHAKE_RATE_MAX_BURST,
            )
        };
        if table.len() >= cap && !table.contains_key(&key) {
            table.retain(|_, (ts, _)| now.saturating_duration_since(*ts) < window);
            if table.len() >= cap {
                if is_known_authorized {
                    // Never lock out an authorized peer; evict the oldest entry instead.
                    if let Some((&oldest, _)) = table.iter().min_by_key(|(_, (ts, _))| *ts) {
                        table.remove(&oldest);
                    }
                } else {
                    return false;
                }
            }
        }
        let slot = table.entry(key).or_insert((now, 0));
        if now.saturating_duration_since(slot.0) >= window {
            *slot = (now, 1);
            true
        } else if slot.1 < max_burst {
            slot.1 += 1;
            true
        } else {
            false
        }
    }
}

// ── Virtual IPv6 Device for smoltcp (Zero TUN, Zero Root!) ──────────────────

struct VirtualRxToken(Vec<u8>);

impl RxToken for VirtualRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.0)
    }
}

struct VirtualTxToken<'a>(&'a mut VecDeque<Vec<u8>>);

impl<'a> TxToken for VirtualTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let res = f(&mut buf);
        if self.0.len() < MAX_PKT_QUEUE {
            self.0.push_back(buf);
        }
        res
    }
}

struct VirtualIpDevice {
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
}

impl VirtualIpDevice {
    fn new() -> Self {
        Self {
            rx_queue: VecDeque::new(),
            tx_queue: VecDeque::new(),
        }
    }
}

impl Device for VirtualIpDevice {
    type RxToken<'a> = VirtualRxToken where Self: 'a;
    type TxToken<'a> = VirtualTxToken<'a> where Self: 'a;

    fn receive(&mut self, _timestamp: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx_queue.pop_front()?;
        Some((VirtualRxToken(pkt), VirtualTxToken(&mut self.tx_queue)))
    }

    fn transmit(&mut self, _timestamp: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(VirtualTxToken(&mut self.tx_queue))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        caps.max_transmission_unit = TUNNEL_MTU;
        caps
    }
}

fn smol_now(epoch: StdInstant) -> SmolInstant {
    SmolInstant::from_micros(epoch.elapsed().as_micros() as i64)
}

fn ipv6_to_smol(v6: Ipv6Addr) -> Ipv6Address {
    Ipv6Address::from_octets(v6.octets())
}

fn extract_ipv6_src_dst(pkt: &[u8]) -> Option<(Ipv6Addr, Ipv6Addr)> {
    if pkt.len() < 40 || (pkt[0] >> 4) != 6 {
        return None;
    }
    let mut s = [0u8; 16];
    let mut d = [0u8; 16];
    s.copy_from_slice(&pkt[8..24]);
    d.copy_from_slice(&pkt[24..40]);
    Some((Ipv6Addr::from(s), Ipv6Addr::from(d)))
}

/// Strictly validates that `pkt` is a direct IPv6 TCP packet (no IPv6 extension headers or
/// fragmentation that could smuggle SYNs past the port filter). Returns `Some((dst_port, is_syn_only))`
/// for valid direct IPv6/TCP packets, or `None` for any non-TCP / extension-header / malformed packet.
fn parse_direct_ipv6_tcp(pkt: &[u8]) -> Option<(u16, bool)> {
    if pkt.len() < 60 || (pkt[0] >> 4) != 6 {
        return None;
    }
    if pkt[6] != 6 {
        return None;
    }
    let dst_port = u16::from_be_bytes([pkt[42], pkt[43]]);
    let flags = pkt[53];
    let is_syn_only = (flags & 0x02) != 0 && (flags & 0x10) == 0;
    Some((dst_port, is_syn_only))
}

fn make_tcp_socket() -> TcpSocket<'static> {
    let rx = TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]);
    let tx = TcpSocketBuffer::new(vec![0u8; TCP_BUF_SIZE]);
    let mut s = TcpSocket::new(rx, tx);
    s.set_nagle_enabled(false);
    s.set_keep_alive(Some(smoltcp::time::Duration::from_secs(20)));
    s.set_timeout(Some(smoltcp::time::Duration::from_secs(60)));
    s
}

// ── Server Peer Gate (PeerRegistry + Pair-Once + Single-Controller Lock) ────

#[derive(Debug, Clone)]
pub struct PeerGateConfig {
    pub peers_file: Option<PathBuf>,
    pub max_active_controllers: usize,
    pub pair_once: bool,
    pub pair_window_secs: u64,
    pub strict_peer_auth: bool,
}

impl Default for PeerGateConfig {
    fn default() -> Self {
        Self {
            peers_file: None,
            max_active_controllers: crate::peers::DEFAULT_MAX_ACTIVE_CONTROLLERS as usize,
            pair_once: true,
            pair_window_secs: crate::peers::DEFAULT_PAIR_WINDOW_SECS,
            strict_peer_auth: false,
        }
    }
}

struct PeerGate {
    cfg: PeerGateConfig,
    started_at: StdInstant,
    active_peer: Option<[u8; 32]>,
    paired_peers: HashSet<[u8; 32]>,
    cached_reg: Option<PeerRegistry>,
    cached_mtime: Option<SystemTime>,
    last_reject_log: Option<StdInstant>,
}

impl PeerGate {
    fn new(cfg: PeerGateConfig) -> Self {
        Self {
            cfg,
            started_at: StdInstant::now(),
            active_peer: None,
            paired_peers: HashSet::new(),
            cached_reg: None,
            cached_mtime: None,
            last_reject_log: None,
        }
    }

    fn log_reject_rate_limited(&mut self, key_str: &str, reason: &str) {
        let now = StdInstant::now();
        if self
            .last_reject_log
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(10))
        {
            return;
        }
        self.last_reject_log = Some(now);
        let short = if key_str.len() > 20 { &key_str[..20] } else { key_str };
        eprintln!(
            "tailcat: rejected peer {short}... ({reason}; run 'lattice tailcat pair-open' or use the originally paired --key)"
        );
    }

    fn reload_registry_cached(&mut self) -> Option<PeerRegistry> {
        let path = self.cfg.peers_file.as_deref()?;
        let Ok(meta) = std::fs::metadata(path) else {
            self.cached_reg = None;
            self.cached_mtime = None;
            return None;
        };
        let mtime = meta.modified().ok();
        if self.cached_reg.is_some() && self.cached_mtime == mtime {
            return self.cached_reg.clone();
        }
        match PeerRegistry::load_from(path) {
            Ok(reg) => {
                self.cached_mtime = mtime;
                self.cached_reg = Some(reg.clone());
                Some(reg)
            }
            Err(_) => self.cached_reg.clone(),
        }
    }

    fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn registry_has_active_peer(reg: &PeerRegistry, pubkey: &str) -> bool {
        reg.peers
            .iter()
            .any(|p| !p.revoked && p.tailcat_pubkey == pubkey)
    }

    fn registry_has_revoked_peer(reg: &PeerRegistry, pubkey: &str) -> bool {
        reg.peers
            .iter()
            .any(|p| p.revoked && p.tailcat_pubkey == pubkey)
    }

    /// Returns `true` if `peer_pub` is already an explicitly authorized active peer
    /// (grants priority rate-limit bucket so unknown-key floods cannot lock out paired peers).
    fn is_known_active_peer(&mut self, peer_pub: [u8; 32]) -> bool {
        let key_str = format_nodekey(&peer_pub);
        if let Some(reg) = self.reload_registry_cached() {
            return Self::registry_has_active_peer(&reg, &key_str);
        }
        self.paired_peers.contains(&peer_pub)
    }

    /// Read-only admission pre-check before WireGuard PSK proof (`MeowPing` / `WG_TYPE_INITIATION`).
    /// NEVER mutates `peers.json`, NEVER closes `pair_once`, and NEVER claims `active_peer`.
    fn can_attempt_handshake(&mut self, peer_pub: [u8; 32]) -> bool {
        let key_str = format_nodekey(&peer_pub);

        // 1. Single active controller lock
        if self.cfg.max_active_controllers == 1
            && let Some(active) = self.active_peer
            && active != peer_pub
        {
            self.log_reject_rate_limited(&key_str, "single-controller lock active");
            return false;
        }

        // 2. Authoritative persistent PeerRegistry when peers.json exists on disk
        if let Some(reg) = self.reload_registry_cached() {
            if reg.mode == crate::peers::PeerAuthMode::OpenBearer {
                return true;
            }
            if Self::registry_has_active_peer(&reg, &key_str) {
                return true;
            }
            if Self::registry_has_revoked_peer(&reg, &key_str) {
                self.log_reject_rate_limited(&key_str, "peer revoked in peers.json");
                return false;
            }
            let open = reg.is_pair_window_open_at(Self::now_unix_secs());
            if !open {
                self.log_reject_rate_limited(&key_str, "pair_window closed in peers.json");
            }
            return open;
        }
        if self.cfg.strict_peer_auth {
            return false;
        }

        // 3. In-memory pair-once + pair window fallback (when no peers.json file exists)
        if self.cfg.pair_once {
            if self.paired_peers.contains(&peer_pub) {
                return true;
            }
            if !self.paired_peers.is_empty() {
                return false;
            }
            if self.cfg.pair_window_secs > 0
                && self.started_at.elapsed() > Duration::from_secs(self.cfg.pair_window_secs)
            {
                return false;
            }
            return true;
        }

        true
    }

    /// Commits peer enrollment & single-controller lock ONLY AFTER the peer has cryptographically
    /// proven knowledge of the 256-bit WireGuard PSK via a valid decrypted `WG_TYPE_DATA` packet.
    fn commit_authenticated_peer(&mut self, peer_pub: [u8; 32]) -> bool {
        let key_str = format_nodekey(&peer_pub);

        // 1. Single active controller lock
        if self.cfg.max_active_controllers == 1
            && let Some(active) = self.active_peer
            && active != peer_pub
        {
            return false;
        }

        // 2. Authoritative persistent PeerRegistry when peers.json exists on disk
        if let Some(mut reg) = self.reload_registry_cached() {
            if reg.mode == crate::peers::PeerAuthMode::OpenBearer {
                self.active_peer = Some(peer_pub);
                return true;
            }
            if Self::registry_has_active_peer(&reg, &key_str) {
                self.active_peer = Some(peer_pub);
                return true;
            }
            if Self::registry_has_revoked_peer(&reg, &key_str) {
                return false;
            }
            if reg.is_pair_window_open_at(Self::now_unix_secs()) {
                if reg.allow_peer(&key_str, Some("paired-ui"), None).is_ok() {
                    if let Some(path) = self.cfg.peers_file.as_deref() {
                        let _ = reg.save_to(path);
                        self.cached_mtime =
                            std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
                    }
                    self.cached_reg = Some(reg);
                    self.active_peer = Some(peer_pub);
                    return true;
                }
                return false;
            }
            return false;
        }
        if self.cfg.strict_peer_auth {
            return false;
        }

        // 3. In-memory pair-once + pair window fallback (when no peers.json file exists)
        if self.cfg.pair_once {
            if self.paired_peers.contains(&peer_pub) {
                self.active_peer = Some(peer_pub);
                return true;
            }
            if !self.paired_peers.is_empty() {
                return false;
            }
            if self.cfg.pair_window_secs > 0
                && self.started_at.elapsed() > Duration::from_secs(self.cfg.pair_window_secs)
            {
                return false;
            }
            self.paired_peers.insert(peer_pub);
            self.active_peer = Some(peer_pub);
            return true;
        }

        self.active_peer = Some(peer_pub);
        true
    }

    fn is_still_authorized(&mut self, peer_pub: [u8; 32]) -> bool {
        let key_str = format_nodekey(&peer_pub);
        if let Some(reg) = self.reload_registry_cached()
            && reg.mode != crate::peers::PeerAuthMode::OpenBearer
        {
            // Fail CLOSED even when the last peer was revoked (active_peer_count() == 0)!
            return Self::registry_has_active_peer(&reg, &key_str);
        }
        if self.cfg.strict_peer_auth {
            return false;
        }
        true
    }

    fn disconnect_peer(&mut self, peer_pub: [u8; 32]) {
        if self.active_peer == Some(peer_pub) {
            self.active_peer = None;
        }
    }
}

// ── Pure-Rust Tailcat Server ────────────────────────────────────────────────

struct ServerPeerEntry {
    tunnel: WgPeerTunnel,
    disco_pub: [u8; 32],
    psk_confirmed: bool,
    direct_addr: Option<SocketAddr>,
    last_direct_rx: Option<StdInstant>,
    ip: Ipv6Addr,
    last_seen: StdInstant,
    last_call_me_maybe: Option<StdInstant>,
    disco_rate_window: (StdInstant, u32),
    pending_udp_challenges: HashMap<[u8; 12], StdInstant>,
    fallback_count: u32,
}

impl ServerPeerEntry {
    fn allow_disco_rx(&mut self) -> bool {
        let now = StdInstant::now();
        let window = Duration::from_secs(DERP_DISCO_RATE_WINDOW_SECS);
        if now.saturating_duration_since(self.disco_rate_window.0) >= window {
            self.disco_rate_window = (now, 1);
            true
        } else if self.disco_rate_window.1 < DERP_DISCO_MAX_BURST {
            self.disco_rate_window.1 += 1;
            true
        } else {
            false
        }
    }

    fn record_udp_challenge(&mut self, tx_id: [u8; 12]) {
        let now = StdInstant::now();
        let ttl = Duration::from_secs(DISCO_PING_CHALLENGE_TTL_SECS);
        self.pending_udp_challenges
            .retain(|_, ts| now.saturating_duration_since(*ts) < ttl);
        if self.pending_udp_challenges.len() >= DISCO_PING_CHALLENGE_CAP
            && let Some((&oldest, _)) = self
                .pending_udp_challenges
                .iter()
                .min_by_key(|(_, ts)| **ts)
        {
            self.pending_udp_challenges.remove(&oldest);
        }
        self.pending_udp_challenges.insert(tx_id, now);
    }

    fn verify_and_consume_udp_challenge(&mut self, tx_id: &[u8; 12]) -> bool {
        let Some(ts) = self.pending_udp_challenges.remove(tx_id) else {
            return false;
        };
        ts.elapsed() <= Duration::from_secs(DISCO_PING_CHALLENGE_TTL_SECS)
    }
}

struct BridgedConn {
    handle: SocketHandle,
    peer_pub: Option<[u8; 32]>,
    to_local: mpsc::UnboundedSender<Vec<u8>>,
    from_local: mpsc::UnboundedReceiver<Vec<u8>>,
    local_eof: bool,
    remote_eof_sent: bool,
    pending_write: VecDeque<u8>,
}

fn evict_server_peer(
    peer_pub: [u8; 32],
    peers: &mut HashMap<[u8; 32], ServerPeerEntry>,
    peer_by_ip: &mut HashMap<Ipv6Addr, [u8; 32]>,
    peer_by_idx: &mut HashMap<u32, [u8; 32]>,
    peer_gate: &mut PeerGate,
    sockets: &mut SocketSet<'static>,
    active_conns: &mut Vec<BridgedConn>,
) {
    if let Some(entry) = peers.remove(&peer_pub) {
        peer_by_ip.remove(&entry.ip);
        if let Some(idx) = entry.tunnel.local_index() {
            peer_by_idx.remove(&idx);
        }
        if let Some(next_idx) = entry.tunnel.next_index() {
            peer_by_idx.remove(&next_idx);
        }
        if let Some(prev) = entry.tunnel.previous_index() {
            peer_by_idx.remove(&prev);
        }
    }
    peer_gate.disconnect_peer(peer_pub);
    // Immediately abort every open TCP connection belonging to the revoked peer so
    // backend local sockets on 127.0.0.1:<port> close within milliseconds!
    let mut i = 0;
    while i < active_conns.len() {
        if active_conns[i].peer_pub == Some(peer_pub) {
            let c = active_conns.swap_remove(i);
            let _ = c.to_local.send(Vec::new());
            sockets.get_mut::<TcpSocket>(c.handle).abort();
            sockets.remove(c.handle);
        } else {
            i += 1;
        }
    }
}

pub struct ServerConfig {
    pub node_priv: [u8; 32],
    pub psk: [u8; 32],
    pub region: WireRegion,
    pub derp_cfg: DerpConfig,
    pub allowed_ports: Vec<u16>,
    pub udp_port: u16,
    pub peer_gate: PeerGateConfig,
    pub relay_only: bool,
}

pub struct ServerHandle {
    pub listen_addr: String,
    pub server_ip: Ipv6Addr,
    pub node_pub: [u8; 32],
    shutdown_tx: Option<oneshot::Sender<()>>,
    disconnect_tx: mpsc::UnboundedSender<[u8; 32]>,
    wake_tx: mpsc::UnboundedSender<()>,
}

impl ServerHandle {
    pub fn disconnect_client(&self, peer_pub: [u8; 32]) {
        let _ = self.disconnect_tx.send(peer_pub);
    }

    /// Non-destructively triggers DERP socket tear-down/reconnect and fresh STUN/CallMeMaybe
    /// endpoint discovery after OS sleep/wake or network roaming (`SIGUSR1`).
    pub fn reconnect_on_wake(&self) {
        let _ = self.wake_tx.send(());
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Starts a 100% pure-Rust Tailcat server (`smoltcp` + `WireGuard Noise_IKpsk2` + `DERP v2` +
/// optional STUN/Disco direct UDP) and returns its live `ServerHandle` with its `tc...` address.
pub async fn start_server(cfg: ServerConfig) -> Result<ServerHandle, String> {
    if cfg.region.nodes.is_empty() {
        return Err("Tailcat server DERP region has no nodes".to_string());
    }
    let node_pub = x25519_public(&cfg.node_priv);
    let disco_priv = disco_private_for_node(&cfg.node_priv);
    let disco_pub = x25519_public(&disco_priv);
    let server_ip = tc_addr_for_key(&node_pub);

    let (derp_client, active_node) =
        DerpClient::connect_region(&cfg.region, &cfg.node_priv, &cfg.derp_cfg, true).await?;
    let (derp_reader, derp_writer) = derp_client.into_split();

    // Best-effort UDP socket for STUN + Disco direct-path hole-punching (disabled in relay-only mode)
    let udp = if cfg.relay_only {
        None
    } else {
        match UdpSocket::bind(("0.0.0.0", cfg.udp_port)).await {
            Ok(s) => Some(Arc::new(s)),
            Err(_) => UdpSocket::bind("0.0.0.0:0").await.ok().map(Arc::new),
        }
    };

    let mut public_endpoints: Vec<SocketAddr> = Vec::new();
    if let Some(ref u) = udp
        && active_node.stun_port > 0
        && let Ok(addrs) = crate::derp::resolve_and_validate_derp_host(
            if !active_node.ipv4.is_empty() && !active_node.ipv4.eq_ignore_ascii_case("none") {
                &active_node.ipv4
            } else {
                &active_node.host_name
            },
            active_node.stun_port as u16,
            &cfg.derp_cfg,
        )
        && let Some(sa) = addrs.first()
        && let Some(mapped) = probe_stun_endpoint(u, *sa).await
    {
        public_endpoints.push(mapped);
    }

    let conn_info = WireConnInfo {
        server_public: node_pub,
        server_disco_public: Some(disco_pub),
        preshared_key: cfg.psk.to_vec(),
        hybrid: false,
        regions: vec![cfg.region.clone()],
        region_id: 0,
    };
    let listen_addr = conn_info.encode_addr();

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (disconnect_tx, disconnect_rx) = mpsc::unbounded_channel();
    let (wake_tx, wake_rx) = mpsc::unbounded_channel();

    tokio::spawn(run_server_loop(
        cfg,
        node_pub,
        disco_priv,
        disco_pub,
        server_ip,
        derp_reader,
        derp_writer,
        udp,
        public_endpoints,
        shutdown_rx,
        disconnect_rx,
        wake_rx,
    ));

    Ok(ServerHandle {
        listen_addr,
        server_ip,
        node_pub,
        shutdown_tx: Some(shutdown_tx),
        disconnect_tx,
        wake_tx,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_server_loop(
    cfg: ServerConfig,
    node_pub: [u8; 32],
    disco_priv: [u8; 32],
    disco_pub: [u8; 32],
    server_ip: Ipv6Addr,
    mut derp_reader: DerpReader,
    mut derp_writer: DerpWriter,
    udp: Option<Arc<UdpSocket>>,
    public_endpoints: Vec<SocketAddr>,
    mut shutdown_rx: oneshot::Receiver<()>,
    mut disconnect_rx: mpsc::UnboundedReceiver<[u8; 32]>,
    mut wake_rx: mpsc::UnboundedReceiver<()>,
) {
    let epoch = StdInstant::now();
    let mut device = VirtualIpDevice::new();
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        &mut device,
        smol_now(epoch),
    );
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(ipv6_to_smol(server_ip)), 48));
    });
    let _ = iface
        .routes_mut()
        .add_default_ipv6_route(ipv6_to_smol(server_ip));

    let mut sockets = SocketSet::new(vec![]);
    let allowed_ports: HashSet<u16> = cfg.allowed_ports.iter().copied().collect();
    let mut listen_handles: Vec<(u16, SocketHandle)> = Vec::new();
    for &port in &cfg.allowed_ports {
        for _ in 0..MAX_LISTEN_BACKLOG_PER_PORT {
            let mut sock = make_tcp_socket();
            if sock.listen(port).is_ok() {
                let h = sockets.add(sock);
                listen_handles.push((port, h));
            }
        }
    }

    let mut peers: HashMap<[u8; 32], ServerPeerEntry> = HashMap::new();
    let mut pending_meows: HashMap<[u8; 32], ([u8; 32], StdInstant)> = HashMap::new();
    let mut peer_by_ip: HashMap<Ipv6Addr, [u8; 32]> = HashMap::new();
    let mut peer_by_idx: HashMap<u32, [u8; 32]> = HashMap::new();
    let mut peer_gate = PeerGate::new(cfg.peer_gate);
    let mut active_conns: Vec<BridgedConn> = Vec::new();
    let mut rr_cursor: usize = 0;
    let mut rate_limiter = HandshakeRateLimiter::new();
    let mut last_derp_rx = StdInstant::now();
    let relay_only = cfg.relay_only;

    // Bounded channels prevent OOM under DERP/UDP packet floods!
    let (udp_rx_tx, mut udp_rx_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(UDP_RX_CHANNEL_CAP);
    if let Some(ref u) = udp {
        let u_clone = u.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = u_clone.recv_from(&mut buf).await {
                if udp_rx_tx.try_send((src, buf[..n].to_vec())).is_err()
                    && udp_rx_tx.is_closed()
                {
                    break;
                }
            }
        });
    }

    // Cancel-safe dedicated DERP reader task with bounded backpressure
    let (derp_ev_tx, mut derp_ev_rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
    tokio::spawn(async move {
        while let Ok(ev) = derp_reader.recv().await {
            if derp_ev_tx.send(ev).await.is_err() {
                break;
            }
        }
    });

    let mut poll_tick = tokio::time::interval(Duration::from_millis(5));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keepalive_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(25),
        Duration::from_secs(25),
    );
    keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut revoke_watch_tick = tokio::time::interval(Duration::from_secs(2));
    revoke_watch_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_peers_mtime: Option<SystemTime> = peer_gate
        .cfg
        .peers_file
        .as_deref()
        .and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
    let mut public_endpoints = public_endpoints;

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                // Brief smoltcp FIN/ACK drain before exiting (tailcat.go DrainTCP parity)
                for conn in &mut active_conns {
                    sockets.get_mut::<TcpSocket>(conn.handle).close();
                }
                for _ in 0..10 {
                    iface.poll(smol_now(epoch), &mut device, &mut sockets);
                    while let Some(ip_pkt) = device.tx_queue.pop_front() {
                        if let Some((_, dst_ip)) = extract_ipv6_src_dst(&ip_pkt)
                            && let Some(&peer_pub) = peer_by_ip.get(&dst_ip)
                            && let Some(peer) = peers.get_mut(&peer_pub)
                            && let Ok(wg_pkt) = peer.tunnel.encapsulate(&ip_pkt)
                        {
                            let _ = derp_writer.send_packet(&peer_pub, &wg_pkt).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
                break;
            }
            Some(()) = wake_rx.recv() => {
                // Non-destructive SIGUSR1 wake: reconnect DERP across region nodes + refresh STUN
                if let Ok((dc, active_node)) =
                    DerpClient::connect_region(&cfg.region, &cfg.node_priv, &cfg.derp_cfg, true).await
                {
                    let (mut new_r, new_w) = dc.into_split();
                    let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                    tokio::spawn(async move {
                        while let Ok(ev) = new_r.recv().await {
                            if tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                    });
                    derp_ev_rx = rx;
                    derp_writer = new_w;
                    last_derp_rx = StdInstant::now();
                    if !relay_only
                        && let Some(ref u) = udp
                        && active_node.stun_port > 0
                        && let Ok(addrs) = crate::derp::resolve_and_validate_derp_host(
                            if !active_node.ipv4.is_empty() && !active_node.ipv4.eq_ignore_ascii_case("none") {
                                &active_node.ipv4
                            } else {
                                &active_node.host_name
                            },
                            active_node.stun_port as u16,
                            &cfg.derp_cfg,
                        )
                        && let Some(sa) = addrs.first()
                        && let Some(mapped) = probe_stun_endpoint(u, *sa).await
                    {
                        public_endpoints = vec![mapped];
                        for (pk, peer) in &peers {
                            if !peer.psk_confirmed || peer.disco_pub == [0u8; 32] {
                                continue;
                            }
                            let cmm = seal_disco_packet(
                                &disco_priv,
                                &disco_pub,
                                &peer.disco_pub,
                                &DiscoMessage::CallMeMaybe {
                                    endpoints: public_endpoints.clone(),
                                },
                            );
                            let _ = derp_writer.send_packet(pk, &cmm).await;
                        }
                    }
                }
            }
            _ = revoke_watch_tick.tick() => {
                // Fast <=2s live revocation watcher (only parses peers.json when mtime changes)
                if let Some(path) = peer_gate.cfg.peers_file.as_deref()
                    && let Ok(mtime) = std::fs::metadata(path).and_then(|m| m.modified())
                    && last_peers_mtime != Some(mtime)
                {
                    last_peers_mtime = Some(mtime);
                    let revoked: Vec<[u8; 32]> = peers
                        .keys()
                        .copied()
                        .filter(|k| !peer_gate.is_still_authorized(*k))
                        .collect();
                    for rk in revoked {
                        evict_server_peer(
                            rk,
                            &mut peers,
                            &mut peer_by_ip,
                            &mut peer_by_idx,
                            &mut peer_gate,
                            &mut sockets,
                            &mut active_conns,
                        );
                    }
                }
            }
            Some(revoke_pub) = disconnect_rx.recv() => {
                evict_server_peer(
                    revoke_pub,
                    &mut peers,
                    &mut peer_by_ip,
                    &mut peer_by_idx,
                    &mut peer_gate,
                    &mut sockets,
                    &mut active_conns,
                );
            }
            _ = keepalive_tick.tick() => {
                // Active DERP liveness check (prevents AWS NAT Gateway 350s half-open TCP blackholes!)
                let ping_nonce = random_nonce::<8>();
                let derp_dead = derp_writer.send_keepalive().await.is_err()
                    || derp_writer.send_ping(&ping_nonce).await.is_err()
                    || last_derp_rx.elapsed() > Duration::from_secs(DERP_LIVENESS_DEAD_SECS);
                if derp_dead
                    && let Ok((dc, _)) =
                        DerpClient::connect_region(&cfg.region, &cfg.node_priv, &cfg.derp_cfg, true)
                            .await
                {
                    let (mut new_r, new_w) = dc.into_split();
                    let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                    tokio::spawn(async move {
                        while let Ok(ev) = new_r.recv().await {
                            if tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                    });
                    derp_ev_rx = rx;
                    derp_writer = new_w;
                    last_derp_rx = StdInstant::now();
                }

                // Prune expired pre-PSK MeowPing staging entries and stale unconfirmed peers
                let now_ka = StdInstant::now();
                pending_meows.retain(|_, (_, ts)| {
                    now_ka.saturating_duration_since(*ts) < Duration::from_secs(PENDING_MEOW_TTL_SECS)
                });
                let stale_unconfirmed: Vec<[u8; 32]> = peers
                    .iter()
                    .filter(|(_, p)| !p.psk_confirmed && p.last_seen.elapsed() > Duration::from_secs(PENDING_MEOW_TTL_SECS))
                    .map(|(k, _)| *k)
                    .collect();
                for uk in stale_unconfirmed {
                    evict_server_peer(
                        uk,
                        &mut peers,
                        &mut peer_by_ip,
                        &mut peer_by_idx,
                        &mut peer_gate,
                        &mut sockets,
                        &mut active_conns,
                    );
                }

                // Expire stale direct UDP mappings (>30s without direct RX) & keep active UDP pinholes warm
                for (pk, peer) in peers.iter_mut() {
                    if peer
                        .last_direct_rx
                        .is_some_and(|t| t.elapsed() > Duration::from_secs(30))
                    {
                        if let Some(prev_ep) = peer.direct_addr.take() {
                            peer.fallback_count = peer.fallback_count.saturating_add(1);
                            eprintln!(
                                "[lattice-tailcat] peer {} fell back from direct UDP ({prev_ep}) to DERP relay (fallback #{})",
                                &format_nodekey(pk)[..20],
                                peer.fallback_count
                            );
                        }
                        peer.last_direct_rx = None;
                    } else if let (Some(u), Some(ep)) = (udp.as_deref(), peer.direct_addr)
                        && peer.psk_confirmed
                        && peer.tunnel.is_established()
                        && let Ok(ka) = peer.tunnel.encapsulate(&[])
                    {
                        let _ = u.send_to(&ka, ep).await;
                    }
                    // Release single-controller lock if peer has been silent >90s with 0 open connections
                    if peer.last_seen.elapsed() > Duration::from_secs(90)
                        && !active_conns.iter().any(|c| c.peer_pub == Some(*pk))
                    {
                        peer_gate.disconnect_peer(*pk);
                    }
                }
                let revoked: Vec<[u8; 32]> = peers
                    .iter()
                    .filter(|(_, p)| p.psk_confirmed)
                    .map(|(k, _)| *k)
                    .filter(|k| !peer_gate.is_still_authorized(*k))
                    .collect();
                for rk in revoked {
                    evict_server_peer(
                        rk,
                        &mut peers,
                        &mut peer_by_ip,
                        &mut peer_by_idx,
                        &mut peer_gate,
                        &mut sockets,
                        &mut active_conns,
                    );
                }
            }
            ev_opt = derp_ev_rx.recv() => {
                let Some(ev) = ev_opt else {
                    // Automatic DERP reconnect with jittered backoff & HA failover across all region nodes
                    let mut delay_ms = 500u64;
                    let mut reconnected = false;
                    loop {
                        let wait_ms = delay_ms.saturating_add(jitter_ms(350));
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                        }
                        if let Ok((dc, _)) =
                            DerpClient::connect_region(&cfg.region, &cfg.node_priv, &cfg.derp_cfg, true).await
                        {
                            let (mut new_r, new_w) = dc.into_split();
                            let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                            tokio::spawn(async move {
                                while let Ok(ev) = new_r.recv().await {
                                    if tx.send(ev).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            derp_ev_rx = rx;
                            derp_writer = new_w;
                            last_derp_rx = StdInstant::now();
                            reconnected = true;
                            break;
                        }
                        delay_ms = (delay_ms * 2).min(5_000);
                    }
                    if !reconnected {
                        break;
                    }
                    continue;
                };
                last_derp_rx = StdInstant::now();
                match ev {
                    DerpEvent::PeerGone { node } => {
                        // Anti-forced-downgrade: NEVER let a rogue/transient DERP PeerGone wipe
                        // a healthy active direct UDP path that received authenticated traffic recently!
                        if let Some(entry) = peers.get_mut(&node) {
                            let direct_healthy = entry
                                .last_direct_rx
                                .is_some_and(|t| t.elapsed() < Duration::from_secs(DIRECT_PATH_GRACE_SECS));
                            if !direct_healthy {
                                entry.direct_addr = None;
                                entry.last_direct_rx = None;
                            }
                        }
                        if !active_conns.iter().any(|c| c.peer_pub == Some(node))
                            && !peers.get(&node).is_some_and(|e| {
                                e.last_direct_rx
                                    .is_some_and(|t| t.elapsed() < Duration::from_secs(DIRECT_PATH_GRACE_SECS))
                            })
                        {
                            peer_gate.disconnect_peer(node);
                        }
                    }
                    DerpEvent::Ping(d) => {
                        let _ = derp_writer.send_pong(&d).await;
                    }
                    DerpEvent::RecvPacket { src_node, payload } => {
                        if is_meow_packet(&payload) {
                            let is_known = peer_gate.is_known_active_peer(src_node);
                            if !rate_limiter.allow_with_priority(src_node, is_known) {
                                continue;
                            }
                            if let Some((meow_node, client_disco)) = parse_meow_ping(&payload)
                                && meow_node == src_node
                                && crate::nacl_box::box_beforenm(&disco_priv, &client_disco).is_ok()
                                && peer_gate.can_attempt_handshake(src_node)
                            {
                                // Security (Post-PSK Enrollment): Do NOT write peers.json, do NOT
                                // close pair_once, do NOT claim active_peer lock, and do NOT emit
                                // CallMeMaybe (public IP) until the peer proves the 256-bit PSK
                                // via a valid decrypted WG_TYPE_DATA packet!
                                let now_m = StdInstant::now();
                                if pending_meows.len() >= MAX_PENDING_MEOW_PEERS
                                    && !pending_meows.contains_key(&src_node)
                                {
                                    pending_meows.retain(|_, (_, ts)| {
                                        now_m.saturating_duration_since(*ts)
                                            < Duration::from_secs(PENDING_MEOW_TTL_SECS)
                                    });
                                    if pending_meows.len() >= MAX_PENDING_MEOW_PEERS
                                        && let Some((&oldest, _)) =
                                            pending_meows.iter().min_by_key(|(_, (_, ts))| *ts)
                                    {
                                        pending_meows.remove(&oldest);
                                    }
                                }
                                pending_meows.insert(src_node, (client_disco, now_m));
                                let _ = derp_writer.send_packet(&src_node, &encode_meowed()).await;
                                // Only re-send CallMeMaybe if this peer ALREADY proved the PSK earlier
                                if !relay_only
                                    && !public_endpoints.is_empty()
                                    && let Some(peer) = peers.get(&src_node)
                                    && peer.psk_confirmed
                                    && peer.disco_pub != [0u8; 32]
                                {
                                    let cmm = seal_disco_packet(
                                        &disco_priv,
                                        &disco_pub,
                                        &peer.disco_pub,
                                        &DiscoMessage::CallMeMaybe {
                                            endpoints: public_endpoints.clone(),
                                        },
                                    );
                                    let _ = derp_writer.send_packet(&src_node, &cmm).await;
                                }
                            }
                            continue;
                        }
                        if is_disco_packet(&payload) {
                            // Drop DERP Disco BEFORE decryption for unknown or pre-PSK peers!
                            let Some(peer) = peers.get_mut(&src_node) else {
                                continue;
                            };
                            if !peer.psk_confirmed || peer.disco_pub == [0u8; 32] || !peer.allow_disco_rx() {
                                continue;
                            }
                            // Security: NEVER overwrite peer.disco_pub from DERP Disco frames;
                            // require strict match against the peer's pinned disco_pub!
                            if let Ok((sender_dpub, msg)) = open_disco_packet(&disco_priv, &payload)
                                && sender_dpub == peer.disco_pub
                            {
                                match msg {
                                    DiscoMessage::Ping { tx_id, .. } => {
                                        let pong = seal_disco_packet(
                                            &disco_priv,
                                            &disco_pub,
                                            &sender_dpub,
                                            &DiscoMessage::Pong {
                                                tx_id,
                                                src: SocketAddr::new(IpAddr::V6(peer.ip), 0),
                                            },
                                        );
                                        let _ = derp_writer.send_packet(&src_node, &pong).await;
                                    }
                                    DiscoMessage::CallMeMaybe { endpoints } => {
                                        if relay_only {
                                            continue;
                                        }
                                        if peer.last_call_me_maybe.is_some_and(|t| {
                                            t.elapsed() < Duration::from_secs(CALL_ME_MAYBE_MIN_INTERVAL_SECS)
                                        }) {
                                            continue;
                                        }
                                        peer.last_call_me_maybe = Some(StdInstant::now());
                                        if let Some(ref u) = udp {
                                            for ep in endpoints.into_iter().take(MAX_CALL_ME_MAYBE_ENDPOINTS) {
                                                let tx_id = random_nonce::<12>();
                                                peer.record_udp_challenge(tx_id);
                                                let ping = seal_disco_packet(
                                                    &disco_priv,
                                                    &disco_pub,
                                                    &sender_dpub,
                                                    &DiscoMessage::Ping { tx_id, node_key: node_pub },
                                                );
                                                let _ = u.send_to(&ping, ep).await;
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        handle_server_wg_packet(
                            &cfg.node_priv,
                            cfg.psk,
                            &disco_priv,
                            &disco_pub,
                            &public_endpoints,
                            relay_only,
                            &allowed_ports,
                            Some(src_node),
                            None,
                            &payload,
                            &mut peers,
                            &mut pending_meows,
                            &mut peer_by_ip,
                            &mut peer_by_idx,
                            &mut peer_gate,
                            &mut sockets,
                            &mut active_conns,
                            &mut rate_limiter,
                            &mut device,
                            &mut derp_writer,
                            udp.as_deref(),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
            Some((src_addr, payload)) = udp_rx_rx.recv() => {
                if relay_only {
                    continue;
                }
                if is_disco_packet(&payload) {
                    if let Ok((sender_dpub, msg)) = open_disco_packet(&disco_priv, &payload) {
                        match msg {
                            DiscoMessage::Ping { tx_id, node_key } => {
                                if let Some(peer) = peers.get_mut(&node_key)
                                    && peer.psk_confirmed
                                    && peer.disco_pub == sender_dpub
                                    && peer.allow_disco_rx()
                                {
                                    peer.last_seen = StdInstant::now();
                                    if let Some(ref u) = udp {
                                        let pong = seal_disco_packet(
                                            &disco_priv,
                                            &disco_pub,
                                            &sender_dpub,
                                            &DiscoMessage::Pong { tx_id, src: src_addr },
                                        );
                                        let _ = u.send_to(&pong, src_addr).await;
                                        // Anti-spoofing: do NOT immediately hijack direct_addr on an
                                        // unchallenged UDP Ping; issue a 96-bit tx_id challenge first!
                                        if peer.direct_addr != Some(src_addr) {
                                            let chal_id = random_nonce::<12>();
                                            peer.record_udp_challenge(chal_id);
                                            let chal = seal_disco_packet(
                                                &disco_priv,
                                                &disco_pub,
                                                &sender_dpub,
                                                &DiscoMessage::Ping {
                                                    tx_id: chal_id,
                                                    node_key: node_pub,
                                                },
                                            );
                                            let _ = u.send_to(&chal, src_addr).await;
                                        } else {
                                            peer.last_direct_rx = Some(StdInstant::now());
                                        }
                                    }
                                }
                            }
                            DiscoMessage::Pong { tx_id, .. } => {
                                // Anti-replay / anti-spoofing: ONLY switch direct_addr when
                                // tx_id matches an unconsumed challenge sent by this server!
                                for peer in peers.values_mut() {
                                    if peer.psk_confirmed
                                        && peer.disco_pub == sender_dpub
                                        && peer.verify_and_consume_udp_challenge(&tx_id)
                                    {
                                        peer.direct_addr = Some(src_addr);
                                        peer.last_direct_rx = Some(StdInstant::now());
                                        peer.last_seen = StdInstant::now();
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                handle_server_wg_packet(
                    &cfg.node_priv,
                    cfg.psk,
                    &disco_priv,
                    &disco_pub,
                    &public_endpoints,
                    relay_only,
                    &allowed_ports,
                    None,
                    Some(src_addr),
                    &payload,
                    &mut peers,
                    &mut pending_meows,
                    &mut peer_by_ip,
                    &mut peer_by_idx,
                    &mut peer_gate,
                    &mut sockets,
                    &mut active_conns,
                    &mut rate_limiter,
                    &mut device,
                    &mut derp_writer,
                    udp.as_deref(),
                )
                .await;
            }
            _ = poll_tick.tick() => {}
        }

        // Drive smoltcp + active bridged TCP connections + outbound WireGuard encapsulation
        let now = smol_now(epoch);
        iface.poll(now, &mut device, &mut sockets);

        // Promote newly established listener sockets into bridged local 127.0.0.1:<port> proxies
        for (port, handle) in &mut listen_handles {
            let sock = sockets.get_mut::<TcpSocket>(*handle);
            if sock.is_active() && sock.state() != TcpState::Listen {
                let remote_peer_pub = sock.remote_endpoint().and_then(|ep| match ep.addr {
                    IpAddress::Ipv6(v6) => peer_by_ip.get(&Ipv6Addr::from(v6.octets())).copied(),
                });
                let accepted_handle = *handle;
                // Replenish listener immediately
                let mut replacement = make_tcp_socket();
                let _ = replacement.listen(*port);
                *handle = sockets.add(replacement);

                // Bound concurrent connections to prevent FD/memory exhaustion DoS
                if active_conns.len() >= MAX_ACTIVE_CONNS {
                    sockets.get_mut::<TcpSocket>(accepted_handle).abort();
                    sockets.remove(accepted_handle);
                    continue;
                }

                let (to_local_tx, mut to_local_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let (from_local_tx, from_local_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let target_port = *port;
                tokio::spawn(async move {
                    let Ok(Ok(stream)) = tokio::time::timeout(
                        Duration::from_secs(5),
                        TcpStream::connect(("127.0.0.1", target_port)),
                    )
                    .await
                    else {
                        return;
                    };
                    let _ = stream.set_nodelay(true);
                    let (mut lr, mut lw) = stream.into_split();
                    let read_task = tokio::spawn(async move {
                        let mut buf = vec![0u8; 32 * 1024];
                        loop {
                            match lr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if from_local_tx.send(buf[..n].to_vec()).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    while let Some(chunk) = to_local_rx.recv().await {
                        if chunk.is_empty() {
                            let _ = lw.shutdown().await;
                            break;
                        }
                        if lw.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                    let _ = read_task.await;
                });
                active_conns.push(BridgedConn {
                    handle: accepted_handle,
                    peer_pub: remote_peer_pub,
                    to_local: to_local_tx,
                    from_local: from_local_rx,
                    local_eof: false,
                    remote_eof_sent: false,
                    pending_write: VecDeque::new(),
                });
            }
        }

        // Burst-pump smoltcp up to 8 rounds with round-robin fair QoS scheduling
        for _ in 0..8 {
            pump_bridged_conns(&mut sockets, &mut active_conns, &mut rr_cursor);
            iface.poll(smol_now(epoch), &mut device, &mut sockets);
            if device.tx_queue.is_empty() {
                break;
            }
            while let Some(ip_pkt) = device.tx_queue.pop_front() {
                if let Some((_, dst_ip)) = extract_ipv6_src_dst(&ip_pkt)
                    && let Some(&peer_pub) = peer_by_ip.get(&dst_ip)
                    && let Some(peer) = peers.get_mut(&peer_pub)
                    && let Ok(wg_pkt) = peer.tunnel.encapsulate(&ip_pkt)
                {
                    if let (Some(u), Some(ep)) = (udp.as_deref(), peer.direct_addr) {
                        let _ = u.send_to(&wg_pkt, ep).await;
                    } else {
                        let _ = derp_writer.send_packet(&peer_pub, &wg_pkt).await;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_wg_packet(
    server_priv: &[u8; 32],
    psk: [u8; 32],
    disco_priv: &[u8; 32],
    disco_pub: &[u8; 32],
    public_endpoints: &[SocketAddr],
    relay_only: bool,
    allowed_ports: &HashSet<u16>,
    derp_src: Option<[u8; 32]>,
    udp_src: Option<SocketAddr>,
    pkt: &[u8],
    peers: &mut HashMap<[u8; 32], ServerPeerEntry>,
    pending_meows: &mut HashMap<[u8; 32], ([u8; 32], StdInstant)>,
    peer_by_ip: &mut HashMap<Ipv6Addr, [u8; 32]>,
    peer_by_idx: &mut HashMap<u32, [u8; 32]>,
    peer_gate: &mut PeerGate,
    sockets: &mut SocketSet<'static>,
    active_conns: &mut Vec<BridgedConn>,
    rate_limiter: &mut HandshakeRateLimiter,
    device: &mut VirtualIpDevice,
    derp_writer: &mut DerpWriter,
    udp: Option<&UdpSocket>,
) {
    if pkt.is_empty() {
        return;
    }
    match pkt[0] {
        WG_TYPE_INITIATION => {
            let Ok(sender_pub) = peek_initiation_sender_pubkey(server_priv, pkt) else {
                return;
            };
            if let Some(dsrc) = derp_src
                && dsrc != sender_pub
            {
                return;
            }
            let is_known = peer_gate.is_known_active_peer(sender_pub);
            let rl_key = derp_src.unwrap_or_else(|| {
                udp_src
                    .map(HandshakeRateLimiter::key_for_udp)
                    .unwrap_or(sender_pub)
            });
            if !rate_limiter.allow_with_priority(rl_key, is_known) {
                return;
            }
            if !peer_gate.can_attempt_handshake(sender_pub) {
                return;
            }
            if !peers.contains_key(&sender_pub) {
                if peers.len() >= MAX_CONCURRENT_PEERS {
                    // Prefer evicting unconfirmed staging peers before confirmed peers;
                    // never evict a confirmed peer for an unconfirmed newcomer!
                    let evict_target = peers
                        .iter()
                        .filter(|(_, e)| !e.psk_confirmed)
                        .min_by_key(|(_, e)| e.last_seen)
                        .map(|(k, _)| *k)
                        .or_else(|| {
                            if is_known {
                                peers.iter().min_by_key(|(_, e)| e.last_seen).map(|(k, _)| *k)
                            } else {
                                None
                            }
                        });
                    let Some(oldest_k) = evict_target else {
                        return;
                    };
                    evict_server_peer(
                        oldest_k,
                        peers,
                        peer_by_ip,
                        peer_by_idx,
                        peer_gate,
                        sockets,
                        active_conns,
                    );
                }
                let Ok(tun) = WgPeerTunnel::new(*server_priv, sender_pub, psk) else {
                    return;
                };
                let staged_disco = pending_meows
                    .get(&sender_pub)
                    .map(|(dp, _)| *dp)
                    .unwrap_or([0u8; 32]);
                let cip = tc_addr_for_key(&sender_pub);
                peer_by_ip.insert(cip, sender_pub);
                peers.insert(
                    sender_pub,
                    ServerPeerEntry {
                        tunnel: tun,
                        disco_pub: staged_disco,
                        psk_confirmed: false,
                        direct_addr: None,
                        last_direct_rx: None,
                        ip: cip,
                        last_seen: StdInstant::now(),
                        last_call_me_maybe: None,
                        disco_rate_window: (StdInstant::now(), 0),
                        pending_udp_challenges: HashMap::new(),
                        fallback_count: 0,
                    },
                );
            }
            if let Some(peer) = peers.get_mut(&sender_pub) {
                let evicted_prev = peer.tunnel.previous_index();
                let evicted_next = peer.tunnel.next_index();
                if let Ok(resp) = peer.tunnel.consume_initiation_and_build_response(pkt) {
                    peer.last_seen = StdInstant::now();
                    if let Some(ep) = udp_src
                        && peer.psk_confirmed
                    {
                        peer.direct_addr = Some(ep);
                        peer.last_direct_rx = Some(StdInstant::now());
                    }
                    if let Some(old_idx) = evicted_prev {
                        peer_by_idx.remove(&old_idx);
                    }
                    if let Some(old_next) = evicted_next {
                        peer_by_idx.remove(&old_next);
                    }
                    if let Some(idx) = peer.tunnel.local_index() {
                        peer_by_idx.insert(idx, sender_pub);
                    }
                    if let Some(nidx) = peer.tunnel.next_index() {
                        peer_by_idx.insert(nidx, sender_pub);
                    }
                    if let (Some(u), Some(ep)) = (udp, udp_src) {
                        let _ = u.send_to(&resp, ep).await;
                    } else {
                        let _ = derp_writer.send_packet(&sender_pub, &resp).await;
                    }
                }
            }
        }
        WG_TYPE_DATA if pkt.len() >= 16 => {
            let receiver_idx = u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
            let peer_key = derp_src.or_else(|| peer_by_idx.get(&receiver_idx).copied());
            let Some(pk) = peer_key else { return };
            let Some(peer) = peers.get_mut(&pk) else { return };
            if let Ok(ip_pkt) = peer.tunnel.decapsulate(pkt) {
                // First valid decrypted WG_TYPE_DATA cryptographically proves the 256-bit PSK!
                if !peer.psk_confirmed {
                    if !peer_gate.commit_authenticated_peer(pk) {
                        evict_server_peer(
                            pk,
                            peers,
                            peer_by_ip,
                            peer_by_idx,
                            peer_gate,
                            sockets,
                            active_conns,
                        );
                        return;
                    }
                    let peer = peers.get_mut(&pk).expect("peer present");
                    peer.psk_confirmed = true;
                    if let Some((dp, _)) = pending_meows.remove(&pk)
                        && peer.disco_pub == [0u8; 32]
                    {
                        peer.disco_pub = dp;
                    }
                    // ONLY NOW (after 256-bit PSK proof & authorization commit) reveal server
                    // public endpoints via CallMeMaybe if direct P2P is enabled!
                    if !relay_only && !public_endpoints.is_empty() && peer.disco_pub != [0u8; 32] {
                        let cmm = seal_disco_packet(
                            disco_priv,
                            disco_pub,
                            &peer.disco_pub,
                            &DiscoMessage::CallMeMaybe {
                                endpoints: public_endpoints.to_vec(),
                            },
                        );
                        let _ = derp_writer.send_packet(&pk, &cmm).await;
                    }
                }
                let Some(peer) = peers.get_mut(&pk) else { return };
                peer.last_seen = StdInstant::now();
                if let Some(ep) = udp_src {
                    peer.direct_addr = Some(ep);
                    peer.last_direct_rx = Some(StdInstant::now());
                }
                if ip_pkt.is_empty() {
                    return; // WireGuard keepalive / post-handshake PSK confirmation
                }
                // Verify source IP matches authenticated peer's Tailcat IPv6 (anti-spoofing!)
                let Some((src_ip, _)) = extract_ipv6_src_dst(&ip_pkt) else {
                    return;
                };
                if src_ip != peer.ip {
                    return;
                }
                // Strict IPv6/TCP check: drop non-TCP, IPv6 extension headers, and SYNs to unlisted ports!
                let Some((dst_port, is_syn_only)) = parse_direct_ipv6_tcp(&ip_pkt) else {
                    return;
                };
                if is_syn_only && !allowed_ports.contains(&dst_port) {
                    return;
                }
                if device.rx_queue.len() < MAX_PKT_QUEUE {
                    device.rx_queue.push_back(ip_pkt);
                }
            }
        }
        _ => {}
    }
}

/// Round-robin fair-QoS connection pump: rotates start cursor each tick and caps per-tick send
/// bursts to `8 KiB` so multi-MB file transfers never head-of-line starve interactive RPCs or probes.
fn pump_bridged_conns(
    sockets: &mut SocketSet<'static>,
    conns: &mut Vec<BridgedConn>,
    rr_cursor: &mut usize,
) {
    let n = conns.len();
    if n == 0 {
        *rr_cursor = 0;
        return;
    }
    let start = *rr_cursor % n;
    let mut to_remove: Vec<usize> = Vec::new();
    for step in 0..n {
        let i = (start + step) % n;
        let remove = {
            let conn = &mut conns[i];
            let sock = sockets.get_mut::<TcpSocket>(conn.handle);

            // 1. Pull from smoltcp -> local TCP
            if sock.can_recv() {
                let mut rx_chunk = Vec::new();
                let _ = sock.recv(|buf| {
                    rx_chunk.extend_from_slice(buf);
                    (buf.len(), ())
                });
                if !rx_chunk.is_empty() {
                    let _ = conn.to_local.send(rx_chunk);
                }
            } else if !conn.remote_eof_sent
                && matches!(sock.state(), TcpState::CloseWait | TcpState::Closed | TcpState::TimeWait)
            {
                // Propagate TCP half-close (FIN) to local socket
                let _ = conn.to_local.send(Vec::new());
                conn.remote_eof_sent = true;
            }

            // 2. Pull from local TCP -> smoltcp (with bounded write buffer cap & 8 KiB fair quantum)
            if !conn.local_eof {
                while conn.pending_write.len() < MAX_PENDING_WRITE_BYTES {
                    match conn.from_local.try_recv() {
                        Ok(chunk) => conn.pending_write.extend(chunk),
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            conn.local_eof = true;
                            break;
                        }
                    }
                }
            }
            if !conn.pending_write.is_empty() && sock.can_send() {
                let slice: Vec<u8> = conn.pending_write.iter().copied().take(16 * 1024).collect();
                if let Ok(sent) = sock.send_slice(&slice) {
                    conn.pending_write.drain(..sent);
                }
            }
            if conn.local_eof && conn.pending_write.is_empty() && sock.may_send() {
                sock.close();
            }

            sock.state() == TcpState::Closed
                && conn.pending_write.is_empty()
                && (conn.local_eof || conn.remote_eof_sent)
        };
        if remove {
            to_remove.push(i);
        }
    }
    if !to_remove.is_empty() {
        to_remove.sort_unstable_by(|a, b| b.cmp(a));
        for idx in to_remove {
            let c = conns.swap_remove(idx);
            sockets.remove(c.handle);
        }
    }
    if !conns.is_empty() {
        *rr_cursor = (start + 1) % conns.len();
    } else {
        *rr_cursor = 0;
    }
}

// ── Pure-Rust Tailcat Client ────────────────────────────────────────────────

struct ClientDialReq {
    remote_port: u16,
    to_local: mpsc::UnboundedSender<Vec<u8>>,
    from_local: mpsc::UnboundedReceiver<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct PingStats {
    pub latency_ms: u64,
    pub direct: bool,
    pub endpoint: Option<String>,
    pub derp_region_id: i64,
    pub derp_region_code: String,
}

pub struct ClientHandle {
    pub client_ip: Ipv6Addr,
    pub server_ip: Ipv6Addr,
    dial_tx: mpsc::UnboundedSender<ClientDialReq>,
    ping_tx: mpsc::UnboundedSender<oneshot::Sender<Result<PingStats, String>>>,
    wake_tx: mpsc::UnboundedSender<oneshot::Sender<Result<PingStats, String>>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl ClientHandle {
    /// Connects to a remote Tailcat server (`tc...`), completes `MeowPing` -> `Meowed` AND
    /// the WireGuard `Noise_IKpsk2` handshake, returning a live `ClientHandle` + initial RTT.
    pub async fn connect(
        ci: WireConnInfo,
        client_priv: [u8; 32],
        derp_cfg: DerpConfig,
        udp_port: u16,
        timeout: Duration,
    ) -> Result<(Self, PingStats), String> {
        Self::connect_with_relay_only(
            ci,
            client_priv,
            derp_cfg,
            udp_port,
            timeout,
            relay_only_from_env(),
        )
        .await
    }

    pub async fn connect_with_relay_only(
        ci: WireConnInfo,
        client_priv: [u8; 32],
        derp_cfg: DerpConfig,
        udp_port: u16,
        timeout: Duration,
        relay_only: bool,
    ) -> Result<(Self, PingStats), String> {
        let psk = ci
            .psk_32()
            .ok_or_else(|| "Tailcat address lacks valid 256-bit PSK".to_string())?;
        let server_disco = ci
            .server_disco_public
            .ok_or_else(|| "Tailcat address lacks server disco key".to_string())?;
        let reg = ci
            .regions
            .first()
            .ok_or_else(|| "Tailcat address has no resolved DERP region".to_string())?
            .clone();

        let client_pub = x25519_public(&client_priv);
        let client_disco_priv = disco_private_for_node(&client_priv);
        let client_disco_pub = x25519_public(&client_disco_priv);
        let client_ip = tc_addr_for_key(&client_pub);
        let server_ip = tc_addr_for_key(&ci.server_public);

        let (derp_client, active_node) =
            DerpClient::connect_region(&reg, &client_priv, &derp_cfg, true).await?;
        let (derp_reader, derp_writer) = derp_client.into_split();

        let udp = if relay_only {
            None
        } else {
            match UdpSocket::bind(("0.0.0.0", udp_port)).await {
                Ok(s) => Some(Arc::new(s)),
                Err(_) => UdpSocket::bind("0.0.0.0:0").await.ok().map(Arc::new),
            }
        };
        let mut public_endpoints = Vec::new();
        if !relay_only
            && let Some(ref u) = udp
            && active_node.stun_port > 0
            && let Ok(addrs) = crate::derp::resolve_and_validate_derp_host(
                if !active_node.ipv4.is_empty() && !active_node.ipv4.eq_ignore_ascii_case("none") {
                    &active_node.ipv4
                } else {
                    &active_node.host_name
                },
                active_node.stun_port as u16,
                &derp_cfg,
            )
            && let Some(sa) = addrs.first()
            && let Some(mapped) = probe_stun_endpoint(u, *sa).await
        {
            public_endpoints.push(mapped);
        }

        let (ready_tx, ready_rx) = oneshot::channel();
        let (dial_tx, dial_rx) = mpsc::unbounded_channel();
        let (ping_tx, ping_rx) = mpsc::unbounded_channel();
        let (wake_tx, wake_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        tokio::spawn(run_client_loop(
            client_priv,
            client_pub,
            client_disco_priv,
            client_disco_pub,
            ci.server_public,
            server_disco,
            psk,
            client_ip,
            server_ip,
            reg,
            derp_cfg,
            relay_only,
            derp_reader,
            derp_writer,
            udp,
            public_endpoints,
            ready_tx,
            dial_rx,
            ping_rx,
            wake_rx,
            shutdown_rx,
        ));

        let stats = tokio::time::timeout(timeout, ready_rx)
            .await
            .map_err(|_| format!("Tailcat handshake timed out after {}ms", timeout.as_millis()))?
            .map_err(|_| "Tailcat client task exited during handshake".to_string())??;

        Ok((
            Self {
                client_ip,
                server_ip,
                dial_tx,
                ping_tx,
                wake_tx,
                shutdown_tx: Some(shutdown_tx),
            },
            stats,
        ))
    }

    pub async fn disco_ping(&self, timeout: Duration) -> Result<PingStats, String> {
        let (tx, rx) = oneshot::channel();
        self.ping_tx
            .send(tx)
            .map_err(|_| "Tailcat client disconnected".to_string())?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| "disco ping timed out".to_string())?
            .map_err(|_| "disco ping cancelled".to_string())?
    }

    /// Non-destructive `SIGUSR1` wake/recovery: verifies tunnel liveness first; only tears
    /// down and reconnects DERP + Meow + WireGuard if the tunnel is unhealthy.
    pub async fn wake_and_recover(&self, timeout: Duration) -> Result<PingStats, String> {
        if let Ok(stats) = self.disco_ping(Duration::from_millis(1800)).await {
            return Ok(stats);
        }
        let (tx, rx) = oneshot::channel();
        self.wake_tx
            .send(tx)
            .map_err(|_| "Tailcat client disconnected".to_string())?;
        tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| "Tailcat wake reconnect timed out".to_string())?
            .map_err(|_| "Tailcat wake reconnect cancelled".to_string())?
    }

    /// Starts a local TCP listener on `bind_addr:local_port` forwarding every accepted connection
    /// through the encrypted WireGuard + `smoltcp` tunnel to `remote_port` on the server.
    pub async fn spawn_tcp_forwarder(
        &self,
        bind_addr: &str,
        local_port: u16,
        remote_port: u16,
    ) -> Result<SocketAddr, String> {
        let listener = TcpListener::bind((bind_addr, local_port))
            .await
            .map_err(|e| format!("bind forwarder {bind_addr}:{local_port}: {e}"))?;
        let bound = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let dial_tx = self.dial_tx.clone();
        let conn_sem = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_CONNS));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let (to_local_tx, mut to_local_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let (from_local_tx, from_local_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                if dial_tx
                    .send(ClientDialReq {
                        remote_port,
                        to_local: to_local_tx,
                        from_local: from_local_rx,
                    })
                    .is_err()
                {
                    break;
                }
                tokio::spawn(async move {
                    let _permit = permit;
                    let (mut lr, mut lw) = stream.into_split();
                    let read_task = tokio::spawn(async move {
                        let mut buf = vec![0u8; 32 * 1024];
                        loop {
                            match lr.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if from_local_tx.send(buf[..n].to_vec()).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                    while let Some(chunk) = to_local_rx.recv().await {
                        if chunk.is_empty() {
                            let _ = lw.shutdown().await;
                            break;
                        }
                        if lw.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                    let _ = read_task.await;
                });
            }
        });
        Ok(bound)
    }

    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_client_loop(
    client_priv: [u8; 32],
    client_pub: [u8; 32],
    client_disco_priv: [u8; 32],
    client_disco_pub: [u8; 32],
    server_pub: [u8; 32],
    server_disco_pub: [u8; 32],
    psk: [u8; 32],
    client_ip: Ipv6Addr,
    server_ip: Ipv6Addr,
    region: WireRegion,
    derp_cfg: DerpConfig,
    relay_only: bool,
    mut derp_reader: DerpReader,
    mut derp_writer: DerpWriter,
    udp: Option<Arc<UdpSocket>>,
    public_endpoints: Vec<SocketAddr>,
    ready_tx: oneshot::Sender<Result<PingStats, String>>,
    mut dial_rx: mpsc::UnboundedReceiver<ClientDialReq>,
    mut ping_rx: mpsc::UnboundedReceiver<oneshot::Sender<Result<PingStats, String>>>,
    mut wake_rx: mpsc::UnboundedReceiver<oneshot::Sender<Result<PingStats, String>>>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    let region_id = region.region_id;
    let region_code = region.region_code.clone();
    let mut ready_tx = Some(ready_tx);
    let mut tunnel = match WgPeerTunnel::new(client_priv, server_pub, psk) {
        Ok(t) => t,
        Err(e) => {
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err(e));
            }
            return;
        }
    };

    let epoch = StdInstant::now();
    let mut device = VirtualIpDevice::new();
    let mut iface = Interface::new(
        IfaceConfig::new(HardwareAddress::Ip),
        &mut device,
        smol_now(epoch),
    );
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv6(ipv6_to_smol(client_ip)), 48));
    });
    let _ = iface
        .routes_mut()
        .add_default_ipv6_route(ipv6_to_smol(server_ip));

    let mut sockets = SocketSet::new(vec![]);
    let mut active_conns: Vec<BridgedConn> = Vec::new();
    let mut rr_cursor: usize = 0;
    let mut next_ephemeral_port: u16 = 40000;
    let mut direct_addr: Option<SocketAddr> = None;
    let mut last_direct_rx: Option<StdInstant> = None;
    let mut last_call_me_maybe: Option<StdInstant> = None;
    let mut disco_rate_window: (StdInstant, u32) = (StdInstant::now(), 0);
    let mut pending_udp_challenges: HashMap<[u8; 12], StdInstant> = HashMap::new();
    let mut fallback_count: u32 = 0;

    let (udp_rx_tx, mut udp_rx_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(UDP_RX_CHANNEL_CAP);
    if let Some(ref u) = udp {
        let u_clone = u.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = u_clone.recv_from(&mut buf).await {
                if udp_rx_tx.try_send((src, buf[..n].to_vec())).is_err()
                    && udp_rx_tx.is_closed()
                {
                    break;
                }
            }
        });
    }

    // Cancel-safe dedicated DERP reader task with bounded backpressure
    let (derp_ev_tx, mut derp_ev_rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
    tokio::spawn(async move {
        while let Ok(ev) = derp_reader.recv().await {
            if derp_ev_tx.send(ev).await.is_err() {
                break;
            }
        }
    });

    // Phase 1: Adaptive MeowPing -> Meowed -> WireGuard Noise_IKpsk2 Handshake
    let t_start = StdInstant::now();
    let meow_pkt = encode_meow_ping(&client_pub, &client_disco_pub);
    let _ = derp_writer.send_packet(&server_pub, &meow_pkt).await;

    let mut meowed = false;
    let mut handshake_sent = false;
    let mut backoff_ms = 75u64;
    let mut next_retry = StdInstant::now() + Duration::from_millis(backoff_ms);

    let mut poll_tick = tokio::time::interval(Duration::from_millis(5));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut keepalive_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(25),
        Duration::from_secs(25),
    );
    keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_derp_rx = StdInstant::now();
    let mut pending_pings: HashMap<[u8; 12], (StdInstant, oneshot::Sender<Result<PingStats, String>>)> =
        HashMap::new();
    let mut pending_wake_reply: Option<(StdInstant, oneshot::Sender<Result<PingStats, String>>)> = None;

    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                // Brief FIN/ACK drain on clean shutdown
                for conn in &mut active_conns {
                    sockets.get_mut::<TcpSocket>(conn.handle).close();
                }
                if tunnel.is_established() {
                    for _ in 0..8 {
                        iface.poll(smol_now(epoch), &mut device, &mut sockets);
                        while let Some(ip_pkt) = device.tx_queue.pop_front() {
                            if let Ok(wg_pkt) = tunnel.encapsulate(&ip_pkt) {
                                let _ = derp_writer.send_packet(&server_pub, &wg_pkt).await;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(12)).await;
                    }
                }
                break;
            }
            Some(wake_reply) = wake_rx.recv() => {
                // Reconnect DERP across all region nodes + force fresh MeowPing + WireGuard handshake
                match DerpClient::connect_region(&region, &client_priv, &derp_cfg, true).await {
                    Ok((dc, _)) => {
                        let (mut new_r, mut new_w) = dc.into_split();
                        let _ = new_w.send_packet(&server_pub, &meow_pkt).await;
                        let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                        tokio::spawn(async move {
                            while let Ok(ev) = new_r.recv().await {
                                if tx.send(ev).await.is_err() {
                                    break;
                                }
                            }
                        });
                        derp_ev_rx = rx;
                        derp_writer = new_w;
                        last_derp_rx = StdInstant::now();
                        meowed = false;
                        handshake_sent = false;
                        direct_addr = None;
                        last_direct_rx = None;
                        backoff_ms = 75;
                        next_retry = StdInstant::now() + Duration::from_millis(backoff_ms);
                        pending_wake_reply = Some((StdInstant::now(), wake_reply));
                    }
                    Err(e) => {
                        let _ = wake_reply.send(Err(e));
                    }
                }
            }
            _ = keepalive_tick.tick() => {
                // Active DERP liveness check (recovers immediately from AWS NAT Gateway / sleep half-open TCP!)
                let ping_nonce = random_nonce::<8>();
                let derp_dead = derp_writer.send_keepalive().await.is_err()
                    || derp_writer.send_ping(&ping_nonce).await.is_err()
                    || last_derp_rx.elapsed() > Duration::from_secs(DERP_LIVENESS_DEAD_SECS);
                if derp_dead
                    && let Ok((dc, _)) =
                        DerpClient::connect_region(&region, &client_priv, &derp_cfg, true).await
                {
                    let (mut new_r, mut new_w) = dc.into_split();
                    let direct_healthy = tunnel.is_established()
                        && last_direct_rx.is_some_and(|t| {
                            t.elapsed() < Duration::from_secs(DIRECT_PATH_GRACE_SECS)
                        });
                    if !direct_healthy {
                        let _ = new_w.send_packet(&server_pub, &meow_pkt).await;
                        meowed = false;
                        handshake_sent = false;
                        direct_addr = None;
                        last_direct_rx = None;
                    }
                    let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                    tokio::spawn(async move {
                        while let Ok(ev) = new_r.recv().await {
                            if tx.send(ev).await.is_err() {
                                break;
                            }
                        }
                    });
                    derp_ev_rx = rx;
                    derp_writer = new_w;
                    last_derp_rx = StdInstant::now();
                }
                // Expire stale direct UDP path (>30s without direct RX) to fall back to DERP cleanly
                if last_direct_rx.is_some_and(|t| t.elapsed() > Duration::from_secs(30)) {
                    if let Some(prev_ep) = direct_addr.take() {
                        fallback_count = fallback_count.saturating_add(1);
                        eprintln!(
                            "[lattice-tailcat] client fell back from direct UDP ({prev_ep}) to DERP relay (fallback #{fallback_count})"
                        );
                    }
                    last_direct_rx = None;
                }
                pending_pings.retain(|_, (t0, _)| t0.elapsed() < Duration::from_secs(10));
                pending_udp_challenges
                    .retain(|_, ts| ts.elapsed() < Duration::from_secs(DISCO_PING_CHALLENGE_TTL_SECS));
                if tunnel.needs_rekey()
                    && let Ok(rekey_init) = tunnel.format_handshake_initiation()
                {
                    if let (Some(u), Some(ep)) = (udp.as_deref(), direct_addr) {
                        let _ = u.send_to(&rekey_init, ep).await;
                    } else {
                        let _ = derp_writer.send_packet(&server_pub, &rekey_init).await;
                    }
                } else if tunnel.is_established()
                    && let Ok(ka) = tunnel.encapsulate(&[])
                {
                    if let (Some(u), Some(ep)) = (udp.as_deref(), direct_addr) {
                        let _ = u.send_to(&ka, ep).await;
                    } else {
                        let _ = derp_writer.send_packet(&server_pub, &ka).await;
                    }
                }
            }
            Some(reply_tx) = ping_rx.recv() => {
                let mut tx_id = [0u8; 12];
                let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut tx_id);
                let ping_pkt = seal_disco_packet(
                    &client_disco_priv,
                    &client_disco_pub,
                    &server_disco_pub,
                    &DiscoMessage::Ping { tx_id, node_key: client_pub },
                );
                if let (Some(u), Some(ep)) = (udp.as_deref(), direct_addr) {
                    let _ = u.send_to(&ping_pkt, ep).await;
                } else {
                    let _ = derp_writer.send_packet(&server_pub, &ping_pkt).await;
                }
                pending_pings.insert(tx_id, (StdInstant::now(), reply_tx));
            }
            Some(req) = dial_rx.recv() => {
                if active_conns.len() >= MAX_ACTIVE_CONNS {
                    continue;
                }
                let mut sock = make_tcp_socket();
                let local_p = next_ephemeral_port;
                next_ephemeral_port = if next_ephemeral_port >= 60000 { 40000 } else { next_ephemeral_port + 1 };
                let remote_ep = IpEndpoint::new(IpAddress::Ipv6(ipv6_to_smol(server_ip)), req.remote_port);
                if sock.connect(iface.context(), remote_ep, local_p).is_ok() {
                    let handle = sockets.add(sock);
                    active_conns.push(BridgedConn {
                        handle,
                        peer_pub: None,
                        to_local: req.to_local,
                        from_local: req.from_local,
                        local_eof: false,
                        remote_eof_sent: false,
                        pending_write: VecDeque::new(),
                    });
                }
            }
            ev_opt = derp_ev_rx.recv() => {
                let Some(ev) = ev_opt else {
                    // Automatic DERP reconnect with jittered backoff; preserve active direct P2P
                    // tunnel so a transient DERP disconnect cannot downgrade a healthy UDP session!
                    let mut delay_ms = 500u64;
                    let mut reconnected = false;
                    loop {
                        let wait_ms = delay_ms.saturating_add(jitter_ms(350));
                        tokio::select! {
                            _ = &mut shutdown_rx => break,
                            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                        }
                        if let Ok((dc, _)) =
                            DerpClient::connect_region(&region, &client_priv, &derp_cfg, true).await
                        {
                            let (mut new_r, mut new_w) = dc.into_split();
                            let direct_healthy = tunnel.is_established()
                                && last_direct_rx.is_some_and(|t| {
                                    t.elapsed() < Duration::from_secs(DIRECT_PATH_GRACE_SECS)
                                });
                            if !direct_healthy {
                                let _ = new_w.send_packet(&server_pub, &meow_pkt).await;
                                meowed = false;
                                handshake_sent = false;
                                direct_addr = None;
                                last_direct_rx = None;
                            }
                            let (tx, rx) = mpsc::channel::<DerpEvent>(DERP_RX_CHANNEL_CAP);
                            tokio::spawn(async move {
                                while let Ok(ev) = new_r.recv().await {
                                    if tx.send(ev).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            derp_ev_rx = rx;
                            derp_writer = new_w;
                            last_derp_rx = StdInstant::now();
                            reconnected = true;
                            break;
                        }
                        delay_ms = (delay_ms * 2).min(5_000);
                    }
                    if !reconnected {
                        break;
                    }
                    continue;
                };
                last_derp_rx = StdInstant::now();
                match ev {
                    DerpEvent::Ping(d) => {
                        let _ = derp_writer.send_pong(&d).await;
                    }
                    DerpEvent::RecvPacket { src_node, payload } => {
                        // Security: client ONLY accepts packets from its authenticated server_pub!
                        if src_node != server_pub {
                            continue;
                        }
                        if is_meow_packet(&payload) {
                            if is_meowed_packet(&payload) {
                                meowed = true;
                                // Security: do NOT send CallMeMaybe (client public IP) on unauthenticated
                                // Meowed! Wait until WG_TYPE_RESPONSE verifies the server's 256-bit PSK.
                                if !handshake_sent
                                    && let Ok(init_pkt) = tunnel.format_handshake_initiation()
                                {
                                    handshake_sent = true;
                                    let _ = derp_writer.send_packet(&server_pub, &init_pkt).await;
                                }
                            }
                            continue;
                        }
                        if is_disco_packet(&payload) {
                            let now_d = StdInstant::now();
                            let win = Duration::from_secs(DERP_DISCO_RATE_WINDOW_SECS);
                            let disco_ok = if now_d.saturating_duration_since(disco_rate_window.0) >= win {
                                disco_rate_window = (now_d, 1);
                                true
                            } else if disco_rate_window.1 < DERP_DISCO_MAX_BURST {
                                disco_rate_window.1 += 1;
                                true
                            } else {
                                false
                            };
                            if !disco_ok {
                                continue;
                            }
                            if let Ok((sender_dp, msg)) = open_disco_packet(&client_disco_priv, &payload)
                                && sender_dp == server_disco_pub
                            {
                                match msg {
                                    DiscoMessage::CallMeMaybe { endpoints } => {
                                        if relay_only || !tunnel.is_established() {
                                            continue;
                                        }
                                        if last_call_me_maybe.is_some_and(|t| {
                                            t.elapsed() < Duration::from_secs(CALL_ME_MAYBE_MIN_INTERVAL_SECS)
                                        }) {
                                            continue;
                                        }
                                        last_call_me_maybe = Some(StdInstant::now());
                                        if let Some(ref u) = udp {
                                            for ep in endpoints.into_iter().take(MAX_CALL_ME_MAYBE_ENDPOINTS) {
                                                let tx_id = random_nonce::<12>();
                                                if pending_udp_challenges.len() >= DISCO_PING_CHALLENGE_CAP {
                                                    let ttl = Duration::from_secs(DISCO_PING_CHALLENGE_TTL_SECS);
                                                    pending_udp_challenges.retain(|_, ts| ts.elapsed() < ttl);
                                                }
                                                if pending_udp_challenges.len() < DISCO_PING_CHALLENGE_CAP {
                                                    pending_udp_challenges.insert(tx_id, StdInstant::now());
                                                }
                                                let ping = seal_disco_packet(
                                                    &client_disco_priv,
                                                    &client_disco_pub,
                                                    &server_disco_pub,
                                                    &DiscoMessage::Ping { tx_id, node_key: client_pub },
                                                );
                                                let _ = u.send_to(&ping, ep).await;
                                            }
                                        }
                                    }
                                    DiscoMessage::Pong { tx_id, .. } => {
                                        if let Some((t0, tx)) = pending_pings.remove(&tx_id) {
                                            let _ = tx.send(Ok(PingStats {
                                                latency_ms: t0.elapsed().as_millis() as u64,
                                                direct: false,
                                                endpoint: None,
                                                derp_region_id: region_id,
                                                derp_region_code: region_code.clone(),
                                            }));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        if !payload.is_empty() && payload[0] == WG_TYPE_RESPONSE {
                            if tunnel.consume_handshake_response(&payload).is_ok() {
                                // WireGuard §5.3 confirmation: immediately send an encrypted empty
                                // keepalive so the responder cryptographically verifies our 256-bit
                                // PSK before committing pair_once enrollment & CallMeMaybe!
                                if let Ok(confirm_ka) = tunnel.encapsulate(&[]) {
                                    let _ = derp_writer.send_packet(&server_pub, &confirm_ka).await;
                                }
                                // Only reveal client public endpoints AFTER server proved the 256-bit PSK!
                                if !relay_only && !public_endpoints.is_empty() {
                                    let cmm = seal_disco_packet(
                                        &client_disco_priv,
                                        &client_disco_pub,
                                        &server_disco_pub,
                                        &DiscoMessage::CallMeMaybe {
                                            endpoints: public_endpoints.clone(),
                                        },
                                    );
                                    let _ = derp_writer.send_packet(&server_pub, &cmm).await;
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(PingStats {
                                        latency_ms: t_start.elapsed().as_millis() as u64,
                                        direct: direct_addr.is_some(),
                                        endpoint: direct_addr.map(|a| a.to_string()),
                                        derp_region_id: region_id,
                                        derp_region_code: region_code.clone(),
                                    }));
                                }
                                if let Some((wt0, wtx)) = pending_wake_reply.take() {
                                    let _ = wtx.send(Ok(PingStats {
                                        latency_ms: wt0.elapsed().as_millis() as u64,
                                        direct: direct_addr.is_some(),
                                        endpoint: direct_addr.map(|a| a.to_string()),
                                        derp_region_id: region_id,
                                        derp_region_code: region_code.clone(),
                                    }));
                                }
                            }
                            continue;
                        }
                        if !payload.is_empty() && payload[0] == WG_TYPE_DATA
                            && let Ok(ip_pkt) = tunnel.decapsulate(&payload)
                            && !ip_pkt.is_empty()
                        {
                            // Anti-spoofing: verify exact (server_ip -> client_ip) inner IPv6 endpoints
                            if extract_ipv6_src_dst(&ip_pkt) != Some((server_ip, client_ip)) {
                                continue;
                            }
                            // Client is outbound-only: drop non-TCP/extension-headers and any inbound TCP SYN!
                            let Some((_, is_syn_only)) = parse_direct_ipv6_tcp(&ip_pkt) else {
                                continue;
                            };
                            if is_syn_only {
                                continue;
                            }
                            if device.rx_queue.len() < MAX_PKT_QUEUE {
                                device.rx_queue.push_back(ip_pkt);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some((src_addr, payload)) = udp_rx_rx.recv() => {
                if relay_only {
                    continue;
                }
                if is_disco_packet(&payload) {
                    if let Ok((sender_dp, msg)) = open_disco_packet(&client_disco_priv, &payload)
                        && sender_dp == server_disco_pub
                    {
                        match msg {
                            DiscoMessage::Pong { tx_id, .. } => {
                                // Anti-replay / anti-spoofing: ONLY switch direct_addr when tx_id
                                // matches an unconsumed challenge or pending ping we actually sent!
                                let valid_chal = pending_udp_challenges
                                    .remove(&tx_id)
                                    .is_some_and(|ts| {
                                        ts.elapsed() <= Duration::from_secs(DISCO_PING_CHALLENGE_TTL_SECS)
                                    });
                                let valid_ping = pending_pings.remove(&tx_id);
                                if valid_chal || valid_ping.is_some() {
                                    direct_addr = Some(src_addr);
                                    last_direct_rx = Some(StdInstant::now());
                                    if let Some((t0, tx)) = valid_ping {
                                        let _ = tx.send(Ok(PingStats {
                                            latency_ms: t0.elapsed().as_millis() as u64,
                                            direct: true,
                                            endpoint: Some(src_addr.to_string()),
                                            derp_region_id: region_id,
                                            derp_region_code: region_code.clone(),
                                        }));
                                    }
                                }
                            }
                            DiscoMessage::Ping { tx_id, .. } => {
                                let now_d = StdInstant::now();
                                let win = Duration::from_secs(DERP_DISCO_RATE_WINDOW_SECS);
                                let disco_ok = if now_d.saturating_duration_since(disco_rate_window.0) >= win {
                                    disco_rate_window = (now_d, 1);
                                    true
                                } else if disco_rate_window.1 < DERP_DISCO_MAX_BURST {
                                    disco_rate_window.1 += 1;
                                    true
                                } else {
                                    false
                                };
                                if !disco_ok {
                                    continue;
                                }
                                if let Some(ref u) = udp {
                                    let pong = seal_disco_packet(
                                        &client_disco_priv,
                                        &client_disco_pub,
                                        &server_disco_pub,
                                        &DiscoMessage::Pong { tx_id, src: src_addr },
                                    );
                                    let _ = u.send_to(&pong, src_addr).await;
                                    // Do NOT switch direct_addr from an unchallenged UDP Ping;
                                    // issue a reverse 96-bit tx_id challenge first!
                                    if direct_addr != Some(src_addr) {
                                        let chal_id = random_nonce::<12>();
                                        if pending_udp_challenges.len() < DISCO_PING_CHALLENGE_CAP {
                                            pending_udp_challenges.insert(chal_id, StdInstant::now());
                                        }
                                        let chal = seal_disco_packet(
                                            &client_disco_priv,
                                            &client_disco_pub,
                                            &server_disco_pub,
                                            &DiscoMessage::Ping {
                                                tx_id: chal_id,
                                                node_key: client_pub,
                                            },
                                        );
                                        let _ = u.send_to(&chal, src_addr).await;
                                    } else {
                                        last_direct_rx = Some(StdInstant::now());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                if !payload.is_empty() && payload[0] == WG_TYPE_DATA
                    && let Ok(ip_pkt) = tunnel.decapsulate(&payload)
                    && !ip_pkt.is_empty()
                {
                    if extract_ipv6_src_dst(&ip_pkt) != Some((server_ip, client_ip)) {
                        continue;
                    }
                    direct_addr = Some(src_addr);
                    last_direct_rx = Some(StdInstant::now());
                    let Some((_, is_syn_only)) = parse_direct_ipv6_tcp(&ip_pkt) else {
                        continue;
                    };
                    if is_syn_only {
                        continue;
                    }
                    if device.rx_queue.len() < MAX_PKT_QUEUE {
                        device.rx_queue.push_back(ip_pkt);
                    }
                }
            }
            _ = poll_tick.tick() => {
                if !tunnel.is_established() && StdInstant::now() >= next_retry {
                    if !meowed {
                        let _ = derp_writer.send_packet(&server_pub, &meow_pkt).await;
                    } else if let Ok(init_pkt) = tunnel.format_handshake_initiation() {
                        let _ = derp_writer.send_packet(&server_pub, &init_pkt).await;
                    }
                    backoff_ms = (backoff_ms * 2).min(500);
                    next_retry = StdInstant::now() + Duration::from_millis(backoff_ms);
                }
            }
        }

        // Burst-pump smoltcp up to 8 rounds with round-robin fair QoS scheduling
        for _ in 0..8 {
            iface.poll(smol_now(epoch), &mut device, &mut sockets);
            pump_bridged_conns(&mut sockets, &mut active_conns, &mut rr_cursor);
            iface.poll(smol_now(epoch), &mut device, &mut sockets);
            if !tunnel.is_established() || device.tx_queue.is_empty() {
                break;
            }
            while let Some(ip_pkt) = device.tx_queue.pop_front() {
                if let Ok(wg_pkt) = tunnel.encapsulate(&ip_pkt) {
                    if let (Some(u), Some(ep)) = (udp.as_deref(), direct_addr) {
                        let _ = u.send_to(&wg_pkt, ep).await;
                    } else {
                        let _ = derp_writer.send_packet(&server_pub, &wg_pkt).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor_wire::{WireNode, derive_deterministic_keys};
    use crate::derp::test_derp::MockDerpServer;

    #[tokio::test]
    async fn full_e2e_pure_rust_tailcat_tcp_tunnel_port_filter_and_pair_once() {
        // 1. Start in-process MockDerpServer + local TCP echo backend
        let derp = MockDerpServer::spawn().await;
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let (srv_priv, psk) = derive_deterministic_keys("e2e-rust-tailcat-server");
        let (cli1_priv, _) = derive_deterministic_keys("e2e-rust-tailcat-client-1");
        let (cli2_priv, _) = derive_deterministic_keys("e2e-rust-tailcat-client-2");

        let region = WireRegion {
            region_id: 999,
            region_code: "mock".to_string(),
            region_name: "Mock Loopback DERP".to_string(),
            nodes: vec![derp.wire_node()],
        };

        // 2. Start Pure-Rust Tailcat Server with pair_once=true & max_active_controllers=1
        let server = start_server(ServerConfig {
            node_priv: srv_priv,
            psk,
            region,
            derp_cfg: DerpConfig::default(),
            allowed_ports: vec![backend_port],
            udp_port: 0,
            peer_gate: PeerGateConfig {
                peers_file: None,
                max_active_controllers: 1,
                pair_once: true,
                pair_window_secs: 300,
                strict_peer_auth: false,
            },
            relay_only: false,
        })
        .await
        .expect("start pure-Rust Tailcat server");

        let ci = WireConnInfo::parse_addr(&server.listen_addr).expect("parse server tc addr");

        // 3. Client 1 connects -> auto-pairs -> completes Noise_IKpsk2 handshake!
        let (cli1, stats) = ClientHandle::connect(
            ci.clone(),
            cli1_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("client 1 connects through DERP v2 + WireGuard Noise_IKpsk2");
        assert_eq!(stats.derp_region_id, 1);

        // 3b. Non-destructive wake_and_recover verifies liveness & returns stats cleanly
        let wake_stats = cli1
            .wake_and_recover(Duration::from_secs(3))
            .await
            .expect("wake_and_recover succeeds");
        assert_eq!(wake_stats.derp_region_id, 1);

        // 4. Forward local TCP -> remote backend_port over smoltcp IPv6/TCP + WireGuard + DERP v2!
        let fwd_addr = cli1
            .spawn_tcp_forwarder("127.0.0.1", 0, backend_port)
            .await
            .expect("spawn TCP forwarder");

        let mut tcp = TcpStream::connect(fwd_addr).await.unwrap();
        let payload = b"HELLO_PURE_RUST_TAILCAT_ZERO_GO_ZERO_GVISOR_1234567890!";
        tcp.write_all(payload).await.unwrap();
        let mut echoed = vec![0u8; payload.len()];
        tokio::time::timeout(Duration::from_secs(5), tcp.read_exact(&mut echoed))
            .await
            .expect("read timeout")
            .expect("read echo");
        assert_eq!(&echoed, payload);

        // 5. Unlisted port MUST be blocked by server defense-in-depth port filter!
        let secret_backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let blocked_port = secret_backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = secret_backend.accept().await {
                let _ = s.write_all(b"SHOULD_NEVER_REACH").await;
            }
        });
        let blocked_fwd = cli1
            .spawn_tcp_forwarder("127.0.0.1", 0, blocked_port)
            .await
            .expect("spawn blocked-port forwarder");
        let mut blocked_tcp = TcpStream::connect(blocked_fwd).await.unwrap();
        let mut probe_buf = [0u8; 32];
        let blocked_res =
            tokio::time::timeout(Duration::from_millis(350), blocked_tcp.read(&mut probe_buf)).await;
        assert!(
            blocked_res.is_err() || matches!(blocked_res, Ok(Ok(0))),
            "unlisted port {blocked_port} MUST be dropped by server port filter"
        );

        // 6. Client 2 MUST be REJECTED by pair-once + single-controller lock!
        let cli2_res = ClientHandle::connect(
            ci,
            cli2_priv,
            DerpConfig::default(),
            0,
            Duration::from_millis(700),
        )
        .await;
        assert!(
            cli2_res.is_err(),
            "second unauthorized client MUST be rejected when pair_once + single-controller lock is active"
        );

        // 7. Live server revocation MUST cut off Client 1 immediately!
        server.disconnect_client(x25519_public(&cli1_priv));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = tcp.write_all(b"after-revoke").await;
        let mut after_buf = [0u8; 16];
        let after_res =
            tokio::time::timeout(Duration::from_millis(300), tcp.read(&mut after_buf)).await;
        assert!(
            after_res.is_err() || matches!(after_res, Ok(Ok(0))),
            "revoked client MUST NOT receive further data through tunnel"
        );

        drop(cli1);
        drop(server);
        drop(derp);
    }

    #[test]
    fn ipv6_extension_header_syn_smuggling_is_dropped() {
        // Craft a 64-byte IPv6 packet with Hop-by-Hop extension header (next_header = 0, not 6)
        let mut ext_pkt = vec![0u8; 64];
        ext_pkt[0] = 0x60; // IPv6
        ext_pkt[6] = 0; // Hop-by-Hop extension header
        assert!(parse_direct_ipv6_tcp(&ext_pkt).is_none());

        // Craft a direct IPv6 TCP SYN packet to port 3478
        let mut syn_pkt = vec![0u8; 60];
        syn_pkt[0] = 0x60;
        syn_pkt[6] = 6; // direct TCP
        syn_pkt[42..44].copy_from_slice(&3478u16.to_be_bytes());
        syn_pkt[53] = 0x02; // SYN only
        assert_eq!(parse_direct_ipv6_tcp(&syn_pkt), Some((3478, true)));
    }

    #[tokio::test]
    async fn e2e_bulk_256kib_streaming_and_multinode_derp_failover() {
        let derp = MockDerpServer::spawn().await;
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 16384];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let (srv_priv, psk) = derive_deterministic_keys("bulk-256k-srv");
        let (cli_priv, _) = derive_deterministic_keys("bulk-256k-cli");

        // Dead node first, live MockDerpServer second -> exercises HA failover across region.nodes!
        let mut dead_node = derp.wire_node();
        dead_node.name = "dead1a".to_string();
        dead_node.derp_port = 1; // unreachable closed port
        let live_node = derp.wire_node();
        let region = WireRegion {
            region_id: 998,
            region_code: "ha".to_string(),
            region_name: "HA Test Region".to_string(),
            nodes: vec![dead_node, live_node],
        };

        let server = start_server(ServerConfig {
            node_priv: srv_priv,
            psk,
            region,
            derp_cfg: DerpConfig::default(),
            allowed_ports: vec![backend_port],
            udp_port: 0,
            peer_gate: PeerGateConfig::default(),
            relay_only: false,
        })
        .await
        .expect("server fails over from dead node 0 to live node 1");

        let ci = WireConnInfo::parse_addr(&server.listen_addr).unwrap();
        let (cli, _) = ClientHandle::connect(
            ci,
            cli_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("client fails over to live node 1 and completes handshake");

        let fwd = cli
            .spawn_tcp_forwarder("127.0.0.1", 0, backend_port)
            .await
            .unwrap();
        let mut tcp = TcpStream::connect(fwd).await.unwrap();
        let (mut r, mut w) = tcp.split();

        // Stream 256 KiB (200+ MTU-1280 IPv6 TCP segments!) bidirectionally and verify exact SHA-256
        let bulk: Vec<u8> = (0..(256 * 1024)).map(|i| ((i * 31 + 17) & 0xff) as u8).collect();
        let expected_hash = lattice_core::sha256_hex(&bulk);
        let write_fut = async {
            w.write_all(&bulk).await.unwrap();
            w.shutdown().await.unwrap();
        };
        let mut received = vec![0u8; bulk.len()];
        let read_fut = async {
            r.read_exact(&mut received).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(write_fut, read_fut);
        })
        .await
        .expect("256 KiB bulk tunnel stream timed out");
        assert_eq!(lattice_core::sha256_hex(&received), expected_hash);

        drop(cli);
        drop(server);
        drop(derp);
    }

    #[tokio::test]
    async fn e2e_aws_ec2_instance_tailcat_onboarding_pair_once_live_revoke_and_replacement() {
        // Full end-to-end simulation of adding an AWS EC2 instance to Lattice over pure-Rust Tailcat
        // with ALL security controls active:
        // - Zero inbound AWS SG ports (outbound DERP v2 only)
        // - Persistent `peers.json` with 5m pair-once window & single-controller lock
        // - ONLY Lattice host port exposed (simulated EC2 internal admin/SSH port blocked)
        // - AWS IMDS IPv4 (169.254.169.254) & IPv6 (fd00:ec2::254) SSRF rejection
        // - Live `peers.json` revocation when 0 active peers remain (fail-closed!) + immediate TCP abort
        // - Controlled replacement UI onboarding via explicit `allow_peer` while revoked UI stays locked out!
        let derp = MockDerpServer::spawn().await;

        // 1. Verify AWS IMDS SSRF addresses are rejected before any dial
        let (aws_priv, aws_psk) = derive_deterministic_keys("aws-ec2-us-east-1-prod");
        let aws_pub = x25519_public(&aws_priv);
        let aws_disco_pub = x25519_public(&disco_private_for_node(&aws_priv));
        for imds_ip in ["169.254.169.254", "fd00:ec2::254"] {
            let imds_ci = WireConnInfo {
                server_public: aws_pub,
                server_disco_public: Some(aws_disco_pub),
                preshared_key: aws_psk.to_vec(),
                hybrid: false,
                regions: vec![WireRegion {
                    region_id: 901,
                    region_code: "evil".into(),
                    region_name: "IMDS".into(),
                    nodes: vec![WireNode {
                        host_name: "derp.aws.example".into(),
                        ipv4: if imds_ip.contains('.') { imds_ip.into() } else { "none".into() },
                        ipv6: if imds_ip.contains(':') { imds_ip.into() } else { "none".into() },
                        derp_port: 443,
                        ..Default::default()
                    }],
                }],
                region_id: 0,
            };
            assert!(
                crate::derp::validate_dial_addr(&imds_ci.encode_addr(), &DerpConfig::default()).is_err(),
                "AWS IMDS IP {imds_ip} MUST be blocked by Tailcat SSRF guard"
            );
        }

        // 2. Start simulated AWS EC2 Lattice host API (127.0.0.1:<aws_host_port>)
        //    AND an unexposed internal EC2 admin/SSH listener (127.0.0.1:<aws_blocked_port>)
        let aws_host = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let aws_host_port = aws_host.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = aws_host.accept().await {
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 1024];
                    loop {
                        match s.read(&mut req_buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 42\r\n\r\n{\"ok\":true,\"host\":\"aws-ec2-us-east-1-prod\"}";
                                if s.write_all(resp).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let aws_internal = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let aws_internal_port = aws_internal.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = aws_internal.accept().await {
                let _ = s.write_all(b"INTERNAL_EC2_SECRET_BANNER").await;
            }
        });

        // 3. Prepare real file-backed `peers.json` on AWS EC2 (default 5m pair-once, 1 controller)
        let tmp_dir = std::env::temp_dir().join(format!(
            "lattice-aws-e2e-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let peers_path = tmp_dir.join("peers.json");
        let mut reg = PeerRegistry::default();
        reg.prepare_for_serve(300, false, 1, false);
        reg.save_to(&peers_path).unwrap();

        let region = WireRegion {
            region_id: 999,
            region_code: "us-east-1-mock".into(),
            region_name: "AWS Mock DERP".into(),
            nodes: vec![derp.wire_node()],
        };

        let server = start_server(ServerConfig {
            node_priv: aws_priv,
            psk: aws_psk,
            region,
            derp_cfg: DerpConfig::default(),
            allowed_ports: vec![aws_host_port], // ONLY Lattice host port exposed!
            udp_port: 0,
            peer_gate: PeerGateConfig {
                peers_file: Some(peers_path.clone()),
                max_active_controllers: 1,
                pair_once: true,
                pair_window_secs: 300,
                strict_peer_auth: false,
            },
            relay_only: false,
        })
        .await
        .expect("start AWS EC2 pure-Rust Tailcat server");

        // 4. Local Hub UI 1 parses & joins the AWS EC2 `tc...` address
        let parsed_meta = crate::parse_address(&server.listen_addr).expect("parse AWS tc addr");
        assert_eq!(parsed_meta["has_preshared_key"], true);
        assert_eq!(parsed_meta["pqc_psk_enabled"], true);

        let ci = WireConnInfo::parse_addr(&server.listen_addr).unwrap();
        let (ui1_priv, _) = derive_deterministic_keys("local-hub-ui-1");
        let (ui2_priv, _) = derive_deterministic_keys("unauthorized-attacker-ui-2");
        let ui1_pub_str = format_nodekey(&x25519_public(&ui1_priv));
        let ui2_pub_str = format_nodekey(&x25519_public(&ui2_priv));

        let (ui1, _stats1) = ClientHandle::connect(
            ci.clone(),
            ui1_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("Hub UI 1 connects & auto-pairs with AWS EC2 instance");

        // Verify `peers.json` on AWS EC2 pinned UI 1 AND immediately closed the 5m pair window
        // once the post-handshake WireGuard PSK confirmation keepalive commits on the server!
        let mut pinned_reg = PeerRegistry::load_from(&peers_path).unwrap();
        for _ in 0..20 {
            if pinned_reg.active_peer_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            pinned_reg = PeerRegistry::load_from(&peers_path).unwrap();
        }
        assert_eq!(pinned_reg.active_peer_count(), 1);
        assert_eq!(pinned_reg.pair_window_until_unix, 0, "pair_once MUST close window after UI 1 pairs");
        assert_eq!(pinned_reg.peers[0].tailcat_pubkey, ui1_pub_str);

        // 5. Verify live HTTP health check reaches AWS EC2 Lattice host through WireGuard + smoltcp
        let fwd_host = ui1
            .spawn_tcp_forwarder("127.0.0.1", 0, aws_host_port)
            .await
            .unwrap();
        let mut conn = TcpStream::connect(fwd_host).await.unwrap();
        conn.write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp_buf = vec![0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(4), conn.read(&mut resp_buf))
            .await
            .expect("AWS health read timeout")
            .expect("AWS health read");
        let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
        assert!(
            resp_str.contains("aws-ec2-us-east-1-prod"),
            "unexpected AWS EC2 response: {resp_str}"
        );

        // 6. Verify unlisted EC2 internal port is DROPPED (zero extra port exposure!)
        let fwd_internal = ui1
            .spawn_tcp_forwarder("127.0.0.1", 0, aws_internal_port)
            .await
            .unwrap();
        let mut blocked_conn = TcpStream::connect(fwd_internal).await.unwrap();
        let mut leak_buf = [0u8; 64];
        let leak_res = tokio::time::timeout(Duration::from_millis(350), blocked_conn.read(&mut leak_buf)).await;
        assert!(
            leak_res.is_err() || matches!(leak_res, Ok(Ok(0))),
            "unlisted AWS internal port MUST NOT be reachable through Tailcat"
        );

        // 7. Unauthorized 2nd UI MUST be rejected even with the exact `tc...` address + PSK!
        let attacker_res = ClientHandle::connect(
            ci.clone(),
            ui2_priv,
            DerpConfig::default(),
            0,
            Duration::from_millis(650),
        )
        .await;
        assert!(
            attacker_res.is_err(),
            "2nd UI MUST be rejected by single-peer pair-once + single-controller lock"
        );

        // 8. Operator runs `lattice tailcat revoke all` on AWS EC2 -> 0 active peers remain!
        //    Verify live 2s `mtime` watcher fails CLOSED and aborts UI 1's active TCP connection!
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut rev_reg = PeerRegistry::load_from(&peers_path).unwrap();
        assert_eq!(rev_reg.revoke("all"), 1);
        assert_eq!(rev_reg.active_peer_count(), 0);
        rev_reg.save_to(&peers_path).unwrap();

        // Wait up to 3.2s for 2s mtime watcher to evict UI 1 and abort its live TCP connection
        tokio::time::sleep(Duration::from_millis(2400)).await;
        let _ = conn.write_all(b"GET /after-revoke HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        let mut post_buf = [0u8; 128];
        let post_res = tokio::time::timeout(Duration::from_millis(400), conn.read(&mut post_buf)).await;
        assert!(
            post_res.is_err() || matches!(post_res, Ok(Ok(0))),
            "revoked UI 1 MUST be disconnected within 2s even when 0 active peers remain in peers.json"
        );
        drop(conn);
        drop(ui1);

        // 9. Even if operator opens a new pair window, explicitly REVOKED UI 1 cannot auto-pair back in!
        let mut reopen_reg = PeerRegistry::load_from(&peers_path).unwrap();
        reopen_reg.open_pair_window(300, false);
        reopen_reg.save_to(&peers_path).unwrap();
        let ui1_retry = ClientHandle::connect(
            ci.clone(),
            ui1_priv,
            DerpConfig::default(),
            0,
            Duration::from_millis(650),
        )
        .await;
        assert!(
            ui1_retry.is_err(),
            "explicitly revoked UI 1 MUST NOT be allowed to auto-pair back in"
        );

        // 10. Operator explicitly authorizes Replacement UI 2 -> UI 2 connects cleanly!
        let mut allow_reg = PeerRegistry::load_from(&peers_path).unwrap();
        allow_reg
            .allow_peer(&ui2_pub_str, Some("replacement-macbook"), None)
            .expect("allow replacement UI 2");
        allow_reg.save_to(&peers_path).unwrap();

        let (ui2, _) = ClientHandle::connect(
            ci,
            ui2_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("explicitly allowed replacement UI 2 connects cleanly to AWS EC2 instance");
        let fwd2 = ui2
            .spawn_tcp_forwarder("127.0.0.1", 0, aws_host_port)
            .await
            .unwrap();
        let mut conn2 = TcpStream::connect(fwd2).await.unwrap();
        conn2
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await
            .unwrap();
        let mut resp2 = vec![0u8; 256];
        let n2 = tokio::time::timeout(Duration::from_secs(4), conn2.read(&mut resp2))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&resp2[..n2]).contains("aws-ec2-us-east-1-prod"));

        // 11. Verify HandshakeRateLimiter drops flood bursts > 12 without unbounded growth
        let mut rl = HandshakeRateLimiter::new();
        let flood_src = [0x42u8; 32];
        for _ in 0..HANDSHAKE_RATE_MAX_BURST {
            assert!(rl.allow(flood_src));
        }
        assert!(!rl.allow(flood_src), "13th handshake in 10s window MUST be rate-limited");

        drop(ui2);
        drop(server);
        drop(derp);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn adversarial_unauthenticated_meow_and_wrong_psk_cannot_steal_pair_once_slot() {
        let derp = MockDerpServer::spawn().await;
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        let tmp_dir = std::env::temp_dir().join(format!(
            "lattice-post-psk-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let peers_path = tmp_dir.join("peers.json");
        let mut reg = PeerRegistry::default();
        reg.prepare_for_serve(300, false, 1, false);
        reg.save_to(&peers_path).unwrap();

        let (srv_priv, real_psk) = derive_deterministic_keys("post-psk-srv");
        let (attacker_priv, wrong_psk) = derive_deterministic_keys("post-psk-attacker");
        let (real_cli_priv, _) = derive_deterministic_keys("post-psk-real-cli");

        let region = WireRegion {
            region_id: 999,
            region_code: "mock".into(),
            region_name: "Mock".into(),
            nodes: vec![derp.wire_node()],
        };
        let server = start_server(ServerConfig {
            node_priv: srv_priv,
            psk: real_psk,
            region,
            derp_cfg: DerpConfig::default(),
            allowed_ports: vec![backend_port],
            udp_port: 0,
            peer_gate: PeerGateConfig {
                peers_file: Some(peers_path.clone()),
                max_active_controllers: 1,
                pair_once: true,
                pair_window_secs: 300,
                strict_peer_auth: false,
            },
            relay_only: false,
        })
        .await
        .unwrap();

        // Attacker knows server_public + region (no real PSK!) and attempts MeowPing + WG Initiation
        let mut forged_ci = WireConnInfo::parse_addr(&server.listen_addr).unwrap();
        forged_ci.preshared_key = wrong_psk.to_vec();
        let atk_res = ClientHandle::connect(
            forged_ci,
            attacker_priv,
            DerpConfig::default(),
            0,
            Duration::from_millis(550),
        )
        .await;
        assert!(atk_res.is_err(), "attacker with wrong PSK MUST fail handshake");

        // CRITICAL: Attacker MUST NOT have stolen the pair_once slot or closed the pair window!
        let reg_after_atk = PeerRegistry::load_from(&peers_path).unwrap();
        assert_eq!(
            reg_after_atk.active_peer_count(),
            0,
            "pre-PSK MeowPing/Initiation MUST NOT enroll attacker in peers.json"
        );
        assert!(
            reg_after_atk.pair_window_until_unix > 0,
            "pair_once window MUST stay open after failed PSK attempt"
        );

        // Legitimate client with the real 256-bit PSK connects, proves PSK, and enrolls cleanly!
        let real_ci = WireConnInfo::parse_addr(&server.listen_addr).unwrap();
        let (cli, _) = ClientHandle::connect(
            real_ci,
            real_cli_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("legitimate client MUST still pair after attacker failed PSK");

        // Wait briefly for post-handshake confirmation keepalive to commit peers.json
        tokio::time::sleep(Duration::from_millis(80)).await;
        let reg_after_real = PeerRegistry::load_from(&peers_path).unwrap();
        assert_eq!(reg_after_real.active_peer_count(), 1);
        assert_eq!(reg_after_real.pair_window_until_unix, 0);
        assert_eq!(
            reg_after_real.peers[0].tailcat_pubkey,
            format_nodekey(&x25519_public(&real_cli_priv))
        );

        let fwd = cli.spawn_tcp_forwarder("127.0.0.1", 0, backend_port).await.unwrap();
        let mut tcp = TcpStream::connect(fwd).await.unwrap();
        tcp.write_all(b"POST_PSK_OK").await.unwrap();
        let mut out = [0u8; 11];
        tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&out, b"POST_PSK_OK");

        drop(cli);
        drop(server);
        drop(derp);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn adversarial_unknown_key_flood_cannot_lock_out_authorized_peer_and_tx_id_blocks_replay() {
        // 1. Fill unknown rate-limiter table completely (1,024+ distinct random attacker keys)
        let mut rl = HandshakeRateLimiter::new();
        for i in 0..(HANDSHAKE_RATE_TABLE_CAP + 200) {
            let mut k = [0u8; 32];
            k[..4].copy_from_slice(&(i as u32).to_le_bytes());
            let _ = rl.allow_with_priority(k, false);
        }
        let extra_unknown = [0xee; 32];
        assert!(
            !rl.allow_with_priority(extra_unknown, false),
            "unknown table must stay bounded and reject unknown overflow"
        );
        // Legitimate already-authorized peer MUST still pass immediately!
        let known_peer = [0x11; 32];
        assert!(
            rl.allow_with_priority(known_peer, true),
            "unknown-key flood MUST NEVER lock out known authorized peers"
        );

        // 2. Verify one-time 96-bit UDP Disco challenge blocks unmatched and replayed Pongs!
        let (srv_priv, psk) = derive_deterministic_keys("chal-srv");
        let (cli_priv, _) = derive_deterministic_keys("chal-cli");
        let cli_pub = x25519_public(&cli_priv);
        let mut entry = ServerPeerEntry {
            tunnel: WgPeerTunnel::new(srv_priv, cli_pub, psk).unwrap(),
            disco_pub: [0x22; 32],
            psk_confirmed: true,
            direct_addr: None,
            last_direct_rx: None,
            ip: tc_addr_for_key(&cli_pub),
            last_seen: StdInstant::now(),
            last_call_me_maybe: None,
            disco_rate_window: (StdInstant::now(), 0),
            pending_udp_challenges: HashMap::new(),
            fallback_count: 0,
        };
        let forged_tx = [0x99; 12];
        assert!(
            !entry.verify_and_consume_udp_challenge(&forged_tx),
            "unmatched/forged Pong tx_id MUST be rejected"
        );
        let real_tx = [0x77; 12];
        entry.record_udp_challenge(real_tx);
        assert!(
            entry.verify_and_consume_udp_challenge(&real_tx),
            "first matching Pong tx_id must succeed"
        );
        assert!(
            !entry.verify_and_consume_udp_challenge(&real_tx),
            "replayed Pong tx_id MUST be rejected"
        );
    }

    #[tokio::test]
    async fn e2e_relay_only_mode_tunnels_over_derp_with_zero_udp_or_direct_ip() {
        let derp = MockDerpServer::spawn().await;
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = backend.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = s.read(&mut buf).await {
                        let _ = s.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        let (srv_priv, psk) = derive_deterministic_keys("relay-only-srv");
        let (cli_priv, _) = derive_deterministic_keys("relay-only-cli");
        let region = WireRegion {
            region_id: 999,
            region_code: "mock".into(),
            region_name: "Mock".into(),
            nodes: vec![derp.wire_node()],
        };
        let server = start_server(ServerConfig {
            node_priv: srv_priv,
            psk,
            region,
            derp_cfg: DerpConfig::default(),
            allowed_ports: vec![backend_port],
            udp_port: 0,
            peer_gate: PeerGateConfig::default(),
            relay_only: true,
        })
        .await
        .expect("start relay-only server");

        let ci = WireConnInfo::parse_addr(&server.listen_addr).unwrap();
        let (cli, stats) = ClientHandle::connect_with_relay_only(
            ci,
            cli_priv,
            DerpConfig::default(),
            0,
            Duration::from_secs(5),
            true,
        )
        .await
        .expect("connect relay-only client");
        assert!(!stats.direct);
        assert!(stats.endpoint.is_none());

        let fwd = cli.spawn_tcp_forwarder("127.0.0.1", 0, backend_port).await.unwrap();
        let mut tcp = TcpStream::connect(fwd).await.unwrap();
        tcp.write_all(b"RELAY_ONLY_PRIVATE_OK").await.unwrap();
        let mut out = [0u8; 21];
        tokio::time::timeout(Duration::from_secs(3), tcp.read_exact(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&out, b"RELAY_ONLY_PRIVATE_OK");

        drop(cli);
        drop(server);
        drop(derp);
    }
}
