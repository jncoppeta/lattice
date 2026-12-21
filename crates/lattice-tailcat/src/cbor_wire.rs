//! Wire-compatible pure-Rust Tailcat CBOR (`tc...`) address codec, key derivation,
//! Tailcat IPv6 mapping (`fd7a:115c:a1e0::/48`), and `MeowPing`/`Meowed` framing.
//!
//! Matches `github.com/tailscale/tailcat` (`wire.go`, `disco.go`, `tailcat.go`) byte-for-byte
//! with zero external CBOR or base64 dependencies.

use std::net::Ipv6Addr;

use ring::digest::{SHA256, digest};
use ring::hmac;
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

pub const MEOW_MAGIC: [u8; 4] = *b"meow";
pub const MEOW_TYPE_PING: u8 = 0x01;
pub const MEOW_TYPE_PONG: u8 = 0x02;

/// Tailcat `ConnInfo` matching `wire.go`'s `wireConnInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireConnInfo {
    /// Server WireGuard `NodePublic` (32 bytes, CBOR key `"p"`).
    pub server_public: [u8; 32],
    /// Server path-discovery `DiscoPublic` (32 bytes, CBOR key `"k"`).
    pub server_disco_public: Option<[u8; 32]>,
    /// WireGuard 256-bit (or 128-bit hybrid) PSK (CBOR key `"q"`).
    pub preshared_key: Vec<u8>,
    /// Experimental Go-only hybrid ML-KEM WireGuard flag (CBOR key `"y"`).
    pub hybrid: bool,
    /// Embedded DERP regions (CBOR key `"r"`).
    pub regions: Vec<WireRegion>,
    /// Public DERP region ID when `regions` is omitted (CBOR key `"i"`).
    pub region_id: i64,
}

/// Embedded DERP region matching `wire.go`'s `wireRegion`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRegion {
    pub region_id: i64,
    pub region_code: String,
    pub region_name: String,
    pub nodes: Vec<WireNode>,
}

/// Embedded DERP node matching `wire.go`'s `wireNode`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireNode {
    pub name: String,
    pub region_id: i64,
    pub host_name: String,
    pub cert_name: String,
    pub ipv4: String,
    pub ipv6: String,
    pub stun_port: i64,
    pub derp_port: i64,
    pub insecure_for_tests: bool,
}

/// Computes the deterministic Curve25519 `NodePublic` from a 32-byte `NodePrivate`.
pub fn x25519_public(priv_bytes: &[u8; 32]) -> [u8; 32] {
    let secret = StaticSecret::from(*priv_bytes);
    PublicKey::from(&secret).to_bytes()
}

/// Standard Curve25519 clamping used by WireGuard & Tailscale key serialization.
pub fn clamp_curve25519(mut raw: [u8; 32]) -> [u8; 32] {
    raw[0] &= 248;
    raw[31] = (raw[31] & 127) | 64;
    raw
}

/// Derives the deterministic Tailcat Disco private key from a NodePrivate key:
/// `clamp(HMAC-SHA256(key=node_priv, msg="github.com/tailscale/tailcat disco key v1"))`.
pub fn disco_private_for_node(node_priv: &[u8; 32]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, node_priv);
    let tag = hmac::sign(&key, b"github.com/tailscale/tailcat disco key v1");
    let mut out = [0u8; 32];
    out.copy_from_slice(&tag.as_ref()[..32]);
    clamp_curve25519(out)
}

/// Maps any 32-byte Tailcat `NodePublic` key to its deterministic Tailcat IPv6 address:
/// `fd7a:115c:a1e0::/48` + first 10 bytes of `node_pub` (matching `tailcat.go`'s `tcAddrForKey`).
pub fn tc_addr_for_key(node_pub: &[u8; 32]) -> Ipv6Addr {
    let mut octets = [0u8; 16];
    octets[0] = 0xfd;
    octets[1] = 0x7a;
    octets[2] = 0x11;
    octets[3] = 0x5c;
    octets[4] = 0xa1;
    octets[5] = 0xe0;
    octets[6..16].copy_from_slice(&node_pub[..10]);
    Ipv6Addr::from(octets)
}

/// Deterministic key derivation from a user seed matching `main.go`'s `deriveDeterministicKeys`.
pub fn derive_deterministic_keys(seed: &str) -> ([u8; 32], [u8; 32]) {
    let mut priv_in = Vec::with_capacity(32 + seed.len());
    priv_in.extend_from_slice(b"lattice-tailcat-node-private-v1\0");
    priv_in.extend_from_slice(seed.as_bytes());
    let priv_digest = digest(&SHA256, &priv_in);
    zeroize::Zeroize::zeroize(&mut priv_in);
    let mut priv_raw = [0u8; 32];
    priv_raw.copy_from_slice(priv_digest.as_ref());
    let priv_key = clamp_curve25519(priv_raw);
    zeroize::Zeroize::zeroize(&mut priv_raw);

    let mut psk_in = Vec::with_capacity(33 + seed.len());
    psk_in.extend_from_slice(b"lattice-tailcat-preshared-key-v1\0");
    psk_in.extend_from_slice(seed.as_bytes());
    let psk_digest = digest(&SHA256, &psk_in);
    zeroize::Zeroize::zeroize(&mut psk_in);
    let mut psk = [0u8; 32];
    psk.copy_from_slice(psk_digest.as_ref());

    (priv_key, psk)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn format_nodekey(pub_bytes: &[u8; 32]) -> String {
    format!("nodekey:{}", hex_encode(pub_bytes))
}

pub fn format_discokey(pub_bytes: &[u8; 32]) -> String {
    format!("discokey:{}", hex_encode(pub_bytes))
}

pub fn format_privkey(priv_bytes: &[u8; 32]) -> String {
    format!("privkey:{}", hex_encode(priv_bytes))
}

pub fn format_psk(psk_bytes: &[u8; 32]) -> String {
    format!("psk:{}", hex_encode(psk_bytes))
}

// ── Meow DERP discovery packets (`disco.go`) ────────────────────────────────

pub fn is_meow_packet(pkt: &[u8]) -> bool {
    pkt.len() >= 4 && pkt[..4] == MEOW_MAGIC
}

pub fn encode_meow_ping(node_pub: &[u8; 32], disco_pub: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 1 + 32 + 32);
    out.extend_from_slice(&MEOW_MAGIC);
    out.push(MEOW_TYPE_PING);
    out.extend_from_slice(node_pub);
    out.extend_from_slice(disco_pub);
    out
}

pub fn encode_meowed() -> Vec<u8> {
    vec![MEOW_MAGIC[0], MEOW_MAGIC[1], MEOW_MAGIC[2], MEOW_MAGIC[3], MEOW_TYPE_PONG]
}

pub fn parse_meow_ping(pkt: &[u8]) -> Option<([u8; 32], [u8; 32])> {
    if pkt.len() < 4 + 1 + 32 + 32 || pkt[..4] != MEOW_MAGIC || pkt[4] != MEOW_TYPE_PING {
        return None;
    }
    let mut node_pub = [0u8; 32];
    let mut disco_pub = [0u8; 32];
    node_pub.copy_from_slice(&pkt[5..37]);
    disco_pub.copy_from_slice(&pkt[37..69]);
    if node_pub.iter().all(|&b| b == 0)
        || disco_pub.iter().all(|&b| b == 0)
        || node_pub == disco_pub
    {
        return None;
    }
    Some((node_pub, disco_pub))
}

pub fn is_meowed_packet(pkt: &[u8]) -> bool {
    pkt.len() >= 5 && pkt[..4] == MEOW_MAGIC && pkt[4] == MEOW_TYPE_PONG
}

// ── Base64url (RFC 4648 §5, no padding) ─────────────────────────────────────

pub fn base64url_encode_nopad(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((data.len() * 4).div_ceil(3));
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
}

pub fn base64url_decode_nopad(input: &str) -> Result<Vec<u8>, String> {
    let s = input.trim().trim_end_matches('=');
    let bytes = s.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err("invalid base64url length".to_string());
    }
    let val = |b: u8| -> Result<u32, String> {
        match b {
            b'A'..=b'Z' => Ok((b - b'A') as u32),
            b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
            b'-' => Ok(62),
            b'_' => Ok(63),
            _ => Err(format!("invalid base64url character 0x{b:02x}")),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    for chunk in bytes.chunks(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk.len() > 2 {
            let c = val(chunk[2])?;
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if chunk.len() > 3 {
                let d = val(chunk[3])?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Ok(out)
}

// ── Minimal RFC 8949 CBOR encoder/decoder for Tailcat wire types ────────────

#[derive(Debug, Clone)]
enum CborVal {
    Uint(u64),
    NegInt(i64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<CborVal>),
    Map(Vec<(String, CborVal)>),
    Bool(bool),
    Null,
}

fn cbor_write_head(out: &mut Vec<u8>, major: u8, val: u64) {
    let prefix = major << 5;
    if val < 24 {
        out.push(prefix | (val as u8));
    } else if val <= u8::MAX as u64 {
        out.push(prefix | 24);
        out.push(val as u8);
    } else if val <= u16::MAX as u64 {
        out.push(prefix | 25);
        out.extend_from_slice(&(val as u16).to_be_bytes());
    } else if val <= u32::MAX as u64 {
        out.push(prefix | 26);
        out.extend_from_slice(&(val as u32).to_be_bytes());
    } else {
        out.push(prefix | 27);
        out.extend_from_slice(&val.to_be_bytes());
    }
}

fn cbor_encode_val(out: &mut Vec<u8>, val: &CborVal) {
    match val {
        CborVal::Uint(n) => cbor_write_head(out, 0, *n),
        CborVal::NegInt(n) => {
            if *n >= 0 {
                cbor_write_head(out, 0, *n as u64);
            } else {
                let mag = (-1i128 - (*n as i128)) as u64;
                cbor_write_head(out, 1, mag);
            }
        }
        CborVal::Bytes(b) => {
            cbor_write_head(out, 2, b.len() as u64);
            out.extend_from_slice(b);
        }
        CborVal::Text(s) => {
            cbor_write_head(out, 3, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        CborVal::Array(items) => {
            cbor_write_head(out, 4, items.len() as u64);
            for item in items {
                cbor_encode_val(out, item);
            }
        }
        CborVal::Map(entries) => {
            cbor_write_head(out, 5, entries.len() as u64);
            for (k, v) in entries {
                cbor_write_head(out, 3, k.len() as u64);
                out.extend_from_slice(k.as_bytes());
                cbor_encode_val(out, v);
            }
        }
        CborVal::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
        CborVal::Null => out.push(0xf6),
    }
}

fn cbor_read_arg(buf: &[u8], pos: &mut usize, add: u8) -> Result<u64, String> {
    if add < 24 {
        return Ok(add as u64);
    }
    match add {
        24 => {
            let b = *buf.get(*pos).ok_or("truncated CBOR u8")?;
            *pos += 1;
            Ok(b as u64)
        }
        25 => {
            let s = buf.get(*pos..*pos + 2).ok_or("truncated CBOR u16")?;
            *pos += 2;
            Ok(u16::from_be_bytes([s[0], s[1]]) as u64)
        }
        26 => {
            let s = buf.get(*pos..*pos + 4).ok_or("truncated CBOR u32")?;
            *pos += 4;
            Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as u64)
        }
        27 => {
            let s = buf.get(*pos..*pos + 8).ok_or("truncated CBOR u64")?;
            *pos += 8;
            Ok(u64::from_be_bytes([
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            ]))
        }
        _ => Err(format!("unsupported CBOR additional info {add}")),
    }
}

fn cbor_decode_val(buf: &[u8], pos: &mut usize, depth: usize) -> Result<CborVal, String> {
    if depth > 16 {
        return Err("CBOR nesting depth exceeded".to_string());
    }
    let ib = *buf.get(*pos).ok_or("unexpected EOF in CBOR")?;
    *pos += 1;
    let major = ib >> 5;
    let add = ib & 0x1f;
    match major {
        0 => Ok(CborVal::Uint(cbor_read_arg(buf, pos, add)?)),
        1 => {
            let arg = cbor_read_arg(buf, pos, add)?;
            let v = -1i128 - (arg as i128);
            let n = i64::try_from(v).map_err(|_| "CBOR negative integer overflow")?;
            Ok(CborVal::NegInt(n))
        }
        2 => {
            let raw_len = cbor_read_arg(buf, pos, add)?;
            let len = usize::try_from(raw_len).map_err(|_| "CBOR byte string length overflow")?;
            let end = pos
                .checked_add(len)
                .ok_or("CBOR byte string offset overflow")?;
            if len > 65536 || end > buf.len() {
                return Err("CBOR byte string out of bounds".to_string());
            }
            let out = buf[*pos..end].to_vec();
            *pos = end;
            Ok(CborVal::Bytes(out))
        }
        3 => {
            let raw_len = cbor_read_arg(buf, pos, add)?;
            let len = usize::try_from(raw_len).map_err(|_| "CBOR text string length overflow")?;
            let end = pos
                .checked_add(len)
                .ok_or("CBOR text string offset overflow")?;
            if len > 65536 || end > buf.len() {
                return Err("CBOR text string out of bounds".to_string());
            }
            let s = std::str::from_utf8(&buf[*pos..end])
                .map_err(|_| "invalid UTF-8 in CBOR text")?
                .to_string();
            *pos = end;
            Ok(CborVal::Text(s))
        }
        4 => {
            let raw_count = cbor_read_arg(buf, pos, add)?;
            let count = usize::try_from(raw_count).map_err(|_| "CBOR array length overflow")?;
            if count > 256 {
                return Err("CBOR array too large".to_string());
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push(cbor_decode_val(buf, pos, depth + 1)?);
            }
            Ok(CborVal::Array(items))
        }
        5 => {
            let raw_count = cbor_read_arg(buf, pos, add)?;
            let count = usize::try_from(raw_count).map_err(|_| "CBOR map length overflow")?;
            if count > 256 {
                return Err("CBOR map too large".to_string());
            }
            let mut entries: Vec<(String, CborVal)> = Vec::with_capacity(count);
            for _ in 0..count {
                let k = match cbor_decode_val(buf, pos, depth + 1)? {
                    CborVal::Text(s) => s,
                    _ => return Err("non-string CBOR map key".to_string()),
                };
                if entries.iter().any(|(ek, _)| ek == &k) {
                    return Err(format!("duplicate CBOR map key '{k}' rejected"));
                }
                let v = cbor_decode_val(buf, pos, depth + 1)?;
                entries.push((k, v));
            }
            Ok(CborVal::Map(entries))
        }
        7 => match add {
            20 => Ok(CborVal::Bool(false)),
            21 => Ok(CborVal::Bool(true)),
            22 | 23 => Ok(CborVal::Null),
            _ => Err(format!("unsupported CBOR simple value {add}")),
        },
        _ => Err(format!("unsupported CBOR major type {major}")),
    }
}

fn cbor_as_i64(v: &CborVal) -> Option<i64> {
    match v {
        CborVal::Uint(n) => i64::try_from(*n).ok(),
        CborVal::NegInt(n) => Some(*n),
        _ => None,
    }
}

fn validate_wire_token(field: &str, val: &str, max_len: usize) -> Result<String, String> {
    if val.len() > max_len {
        return Err(format!("tailcat WireNode '{field}' exceeds max length {max_len}"));
    }
    if val
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'\\' || b == b'"')
    {
        return Err(format!(
            "tailcat WireNode '{field}' contains forbidden control/whitespace character"
        ));
    }
    Ok(val.to_string())
}

fn cbor_as_str(v: &CborVal) -> Option<String> {
    match v {
        CborVal::Text(s) => Some(s.clone()),
        _ => None,
    }
}

impl WireNode {
    fn to_cbor(&self) -> CborVal {
        let mut m = Vec::new();
        if !self.name.is_empty() {
            m.push(("n".into(), CborVal::Text(self.name.clone())));
        }
        if self.region_id != 0 {
            m.push(("i".into(), CborVal::NegInt(self.region_id)));
        }
        if !self.host_name.is_empty() {
            m.push(("h".into(), CborVal::Text(self.host_name.clone())));
        }
        if !self.cert_name.is_empty() {
            m.push(("t".into(), CborVal::Text(self.cert_name.clone())));
        }
        if !self.ipv4.is_empty() {
            m.push(("4".into(), CborVal::Text(self.ipv4.clone())));
        }
        if !self.ipv6.is_empty() {
            m.push(("6".into(), CborVal::Text(self.ipv6.clone())));
        }
        if self.stun_port != 0 {
            m.push(("s".into(), CborVal::NegInt(self.stun_port)));
        }
        if self.derp_port != 0 {
            m.push(("d".into(), CborVal::NegInt(self.derp_port)));
        }
        if self.insecure_for_tests {
            m.push(("x".into(), CborVal::Bool(true)));
        }
        CborVal::Map(m)
    }

    fn from_cbor(val: &CborVal) -> Result<Self, String> {
        let CborVal::Map(entries) = val else {
            return Err("expected CBOR map for WireNode".to_string());
        };
        let mut n = Self::default();
        for (k, v) in entries {
            match k.as_str() {
                "n" => {
                    let s = cbor_as_str(v).unwrap_or_default();
                    n.name = validate_wire_token("name", &s, 128)?;
                }
                "i" => n.region_id = cbor_as_i64(v).unwrap_or(0),
                "h" => {
                    let s = cbor_as_str(v).unwrap_or_default();
                    n.host_name = validate_wire_token("host_name", &s, 255)?;
                }
                "t" => {
                    let s = cbor_as_str(v).unwrap_or_default();
                    n.cert_name = validate_wire_token("cert_name", &s, 255)?;
                }
                "4" => {
                    let s = cbor_as_str(v).unwrap_or_default();
                    n.ipv4 = validate_wire_token("ipv4", &s, 64)?;
                }
                "6" => {
                    let s = cbor_as_str(v).unwrap_or_default();
                    n.ipv6 = validate_wire_token("ipv6", &s, 64)?;
                }
                "s" => {
                    let p = cbor_as_i64(v).unwrap_or(0);
                    if !(0..=65535).contains(&p) {
                        return Err(format!("invalid DERP node STUN port {p}"));
                    }
                    n.stun_port = p;
                }
                "d" => {
                    let p = cbor_as_i64(v).unwrap_or(0);
                    if !(0..=65535).contains(&p) {
                        return Err(format!("invalid DERP node DERP port {p}"));
                    }
                    n.derp_port = p;
                }
                "x" => {
                    if let CborVal::Bool(b) = v {
                        n.insecure_for_tests = *b;
                    }
                }
                _ => {}
            }
        }
        Ok(n)
    }
}

impl WireRegion {
    fn to_cbor(&self) -> CborVal {
        let mut m = Vec::new();
        if self.region_id != 0 {
            m.push(("i".into(), CborVal::NegInt(self.region_id)));
        }
        if !self.region_code.is_empty() {
            m.push(("c".into(), CborVal::Text(self.region_code.clone())));
        }
        if !self.region_name.is_empty() {
            m.push(("m".into(), CborVal::Text(self.region_name.clone())));
        }
        if !self.nodes.is_empty() {
            m.push((
                "N".into(),
                CborVal::Array(self.nodes.iter().map(WireNode::to_cbor).collect()),
            ));
        }
        CborVal::Map(m)
    }

    fn from_cbor(val: &CborVal) -> Result<Self, String> {
        let CborVal::Map(entries) = val else {
            return Err("expected CBOR map for WireRegion".to_string());
        };
        let mut r = Self::default();
        for (k, v) in entries {
            match k.as_str() {
                "i" => r.region_id = cbor_as_i64(v).unwrap_or(0),
                "c" => r.region_code = cbor_as_str(v).unwrap_or_default(),
                "m" => r.region_name = cbor_as_str(v).unwrap_or_default(),
                "N" => {
                    if let CborVal::Array(items) = v {
                        for item in items {
                            r.nodes.push(WireNode::from_cbor(item)?);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(r)
    }
}

impl WireConnInfo {
    /// Encodes this `WireConnInfo` as a `"tc"`-prefixed base64url CBOR Tailcat address.
    /// Matches `tailcat.go`'s `ConnInfo.Addr()` field elision for compact wire encoding.
    pub fn encode_addr(&self) -> String {
        let mut m = Vec::new();
        m.push(("p".into(), CborVal::Bytes(self.server_public.to_vec())));
        if let Some(dk) = self.server_disco_public {
            m.push(("k".into(), CborVal::Bytes(dk.to_vec())));
        }
        if !self.preshared_key.is_empty() {
            let psk_slice = if self.hybrid && self.preshared_key.len() >= 16 {
                &self.preshared_key[..16]
            } else {
                &self.preshared_key[..]
            };
            m.push(("q".into(), CborVal::Bytes(psk_slice.to_vec())));
        }
        if self.hybrid {
            m.push(("y".into(), CborVal::Bool(true)));
        }
        if !self.regions.is_empty() {
            let compacted: Vec<CborVal> = self
                .regions
                .iter()
                .map(|r| {
                    let mut wr = r.clone();
                    wr.region_id = 0;
                    wr.region_code.clear();
                    wr.region_name.clear();
                    for n in &mut wr.nodes {
                        n.region_id = 0;
                        if !n.host_name.is_empty() {
                            n.name.clear();
                        }
                    }
                    wr.to_cbor()
                })
                .collect();
            m.push(("r".into(), CborVal::Array(compacted)));
        }
        if self.region_id != 0 {
            m.push(("i".into(), CborVal::NegInt(self.region_id)));
        }
        let mut cbor_bytes = Vec::with_capacity(128);
        cbor_encode_val(&mut cbor_bytes, &CborVal::Map(m));
        format!("tc{}", base64url_encode_nopad(&cbor_bytes))
    }

    /// Parses a `"tc"`-prefixed Tailcat address back into `WireConnInfo`, rejecting CBOR
    /// nulls and restoring elided RegionID / RegionCode / Node.Name fields (`tailcat.go` parity).
    pub fn parse_addr(addr: &str) -> Result<Self, String> {
        let trimmed = addr.trim();
        if trimmed.len() > 8192 {
            return Err("tailcat address exceeds maximum allowed length (8192 bytes)".to_string());
        }
        let rest = trimmed
            .strip_prefix("tc")
            .ok_or_else(|| "tailcat address must start with 'tc'".to_string())?;
        if rest.is_empty() {
            return Err("empty tailcat address".to_string());
        }
        let cbor_bytes = base64url_decode_nopad(rest)?;
        let mut pos = 0usize;
        let root = cbor_decode_val(&cbor_bytes, &mut pos, 0)?;
        if pos != cbor_bytes.len() {
            return Err("tailcat address contains trailing bytes after CBOR payload".to_string());
        }
        let CborVal::Map(entries) = root else {
            return Err("tailcat address CBOR root must be a map".to_string());
        };
        let mut info = Self::default();
        let mut saw_pub = false;
        for (k, v) in entries {
            match k.as_str() {
                "p" => {
                    let CborVal::Bytes(b) = v else {
                        return Err("tailcat address 'p' must be bytes".to_string());
                    };
                    if b.len() != 32 {
                        return Err(format!("invalid server public key length {}", b.len()));
                    }
                    info.server_public.copy_from_slice(&b);
                    saw_pub = true;
                }
                "k" => {
                    let CborVal::Bytes(b) = v else {
                        return Err("tailcat address 'k' must be bytes".to_string());
                    };
                    if b.len() != 32 {
                        return Err(format!("invalid disco public key length {}", b.len()));
                    }
                    let mut dk = [0u8; 32];
                    dk.copy_from_slice(&b);
                    info.server_disco_public = Some(dk);
                }
                "q" => {
                    let CborVal::Bytes(b) = v else {
                        return Err("tailcat address 'q' must be bytes".to_string());
                    };
                    if b.len() != 32 && b.len() != 16 {
                        return Err(format!("invalid PSK length {} (want 32 or 16)", b.len()));
                    }
                    info.preshared_key = b;
                }
                "y" => {
                    if let CborVal::Bool(b) = v {
                        info.hybrid = b;
                    }
                }
                "r" => {
                    if let CborVal::Array(items) = v {
                        if items.len() > 4 {
                            return Err("tailcat address embeds too many DERP regions (max 4)".to_string());
                        }
                        for (idx, item) in items.iter().enumerate() {
                            if matches!(item, CborVal::Null) {
                                return Err(format!("invalid tailcat address: region {idx} is null"));
                            }
                            let reg = WireRegion::from_cbor(item)?;
                            if reg.nodes.len() > 8 {
                                return Err("tailcat address embeds too many DERP nodes per region (max 8)".to_string());
                            }
                            info.regions.push(reg);
                        }
                    }
                }
                "i" => {
                    info.region_id = cbor_as_i64(&v).unwrap_or(0);
                }
                _ => {}
            }
        }
        if !saw_pub || info.server_public.iter().all(|&b| b == 0) {
            return Err("tailcat address missing non-zero server public key".to_string());
        }
        if info.server_disco_public == Some(info.server_public) {
            return Err(
                "tailcat address rejected: server disco key must be distinct from node public key"
                    .to_string(),
            );
        }
        let want_psk_len = if info.hybrid { 16 } else { 32 };
        if !info.preshared_key.is_empty() && info.preshared_key.len() != want_psk_len {
            return Err(format!(
                "invalid tailcat address: WireGuard pre-shared key length {}, want {want_psk_len}",
                info.preshared_key.len()
            ));
        }
        for (ri, r) in info.regions.iter_mut().enumerate() {
            if r.region_id == 0 {
                r.region_id = (ri as i64) + 1;
            }
            if r.region_code.is_empty() {
                r.region_code = r.region_id.to_string();
            }
            for n in &mut r.nodes {
                if n.name.is_empty() {
                    n.name = n.host_name.clone();
                }
                if n.region_id == 0 {
                    n.region_id = r.region_id;
                }
            }
        }
        Ok(info)
    }

    pub fn has_nonzero_psk(&self) -> bool {
        self.preshared_key.len() == 32 && self.preshared_key.iter().any(|&b| b != 0)
    }

    pub fn psk_32(&self) -> Option<[u8; 32]> {
        if self.preshared_key.len() == 32 {
            let mut out = [0u8; 32];
            out.copy_from_slice(&self.preshared_key);
            if out.iter().any(|&b| b != 0) {
                return Some(out);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tc_address_cbor_roundtrip_matches_wire_format() {
        let (priv_k, psk) = derive_deterministic_keys("lattice-test-seed");
        let pub_k = x25519_public(&priv_k);
        let disco_priv = disco_private_for_node(&priv_k);
        let disco_pub = x25519_public(&disco_priv);

        let ci = WireConnInfo {
            server_public: pub_k,
            server_disco_public: Some(disco_pub),
            preshared_key: psk.to_vec(),
            hybrid: false,
            regions: vec![WireRegion {
                region_id: 901,
                region_code: "priv".to_string(),
                region_name: "Private HQ".to_string(),
                nodes: vec![WireNode {
                    name: "901a".to_string(),
                    region_id: 901,
                    host_name: "derp.corp.example".to_string(),
                    cert_name: String::new(),
                    ipv4: "198.51.100.10".to_string(),
                    ipv6: "none".to_string(),
                    stun_port: 3478,
                    derp_port: 443,
                    insecure_for_tests: false,
                }],
            }],
            region_id: 901,
        };

        let addr = ci.encode_addr();
        assert!(addr.starts_with("tc"));
        let parsed = WireConnInfo::parse_addr(&addr).expect("parse tc addr");
        assert_eq!(parsed.server_public, ci.server_public);
        assert_eq!(parsed.server_disco_public, ci.server_disco_public);
        assert_eq!(parsed.preshared_key, ci.preshared_key);
        assert_eq!(parsed.regions.len(), 1);
        assert_eq!(parsed.regions[0].region_id, 1); // restored after compact elision
        assert_eq!(parsed.regions[0].nodes[0].host_name, "derp.corp.example");
        assert_eq!(parsed.regions[0].nodes[0].name, "derp.corp.example"); // restored
        assert_eq!(parsed.regions[0].nodes[0].ipv4, "198.51.100.10");
        assert!(parsed.has_nonzero_psk());

        let v6 = tc_addr_for_key(&pub_k);
        assert!(v6.to_string().starts_with("fd7a:115c:a1e0:"));
    }

    #[test]
    fn meow_ping_and_pong_roundtrip() {
        let node_pub = [0x11u8; 32];
        let disco_pub = [0x22u8; 32];
        let pkt = encode_meow_ping(&node_pub, &disco_pub);
        assert!(is_meow_packet(&pkt));
        assert!(!is_meowed_packet(&pkt));
        let (np, dp) = parse_meow_ping(&pkt).expect("parse meow ping");
        assert_eq!(np, node_pub);
        assert_eq!(dp, disco_pub);

        let pong = encode_meowed();
        assert!(is_meow_packet(&pong));
        assert!(is_meowed_packet(&pong));
    }

    #[test]
    fn cbor_parser_rejects_duplicate_keys_trailing_bytes_null_regions_and_overflow() {
        // 1. Trailing garbage after valid CBOR map
        let (priv_k, psk) = derive_deterministic_keys("cbor-adv-seed");
        let ci = WireConnInfo {
            server_public: x25519_public(&priv_k),
            server_disco_public: Some(x25519_public(&disco_private_for_node(&priv_k))),
            preshared_key: psk.to_vec(),
            ..Default::default()
        };
        let valid = ci.encode_addr();
        let mut raw = base64url_decode_nopad(valid.strip_prefix("tc").unwrap()).unwrap();
        raw.push(0x00); // trailing byte
        let tampered = format!("tc{}", base64url_encode_nopad(&raw));
        assert!(WireConnInfo::parse_addr(&tampered).is_err());

        // 2. Duplicate CBOR map key ("p" twice) MUST be rejected
        let mut dup_map = vec![0xa2]; // map(2)
        dup_map.extend_from_slice(&[0x61, b'p', 0x58, 32]);
        dup_map.extend_from_slice(&[0x11; 32]);
        dup_map.extend_from_slice(&[0x61, b'p', 0x58, 32]);
        dup_map.extend_from_slice(&[0x22; 32]);
        let dup_addr = format!("tc{}", base64url_encode_nopad(&dup_map));
        assert!(WireConnInfo::parse_addr(&dup_addr).unwrap_err().contains("duplicate"));

        // 3. u64::MAX CBOR byte string length MUST fail safely without OOM/panic
        let overflow_cbor = [0xa1, 0x61, b'p', 0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];
        let overflow_addr = format!("tc{}", base64url_encode_nopad(&overflow_cbor));
        assert!(WireConnInfo::parse_addr(&overflow_addr).is_err());

        // 4. Null region in array MUST be rejected
        let mut null_reg = vec![0xa2, 0x61, b'p', 0x58, 32];
        null_reg.extend_from_slice(&[0x33; 32]);
        null_reg.extend_from_slice(&[0x61, b'r', 0x81, 0xf6]); // "r": [null]
        let null_addr = format!("tc{}", base64url_encode_nopad(&null_reg));
        assert!(WireConnInfo::parse_addr(&null_addr).unwrap_err().contains("null"));

        // 5. CRLF injection in WireNode host_name MUST be rejected at CBOR parse time
        let mut crlf_ci = ci.clone();
        crlf_ci.regions = vec![WireRegion {
            region_id: 901,
            region_code: "x".into(),
            region_name: "x".into(),
            nodes: vec![WireNode {
                host_name: "evil.com\r\nX-Smuggled: 1".into(),
                ..Default::default()
            }],
        }];
        assert!(
            WireConnInfo::parse_addr(&crlf_ci.encode_addr())
                .unwrap_err()
                .contains("control/whitespace")
        );
    }
}
