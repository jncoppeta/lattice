//! Pure-Rust Tailscale Disco (`"TS💬"`) & RFC 5389 STUN Direct UDP Traversal.
//!
//! Matches `tailscale.com/disco` and `tailcat.go`'s `allowAdvertisedEndpoint` /
//! `advertiseEndpoints` wire format byte-for-byte:
//! - Magic: `"TS💬"` (`54 53 f0 9f 92 ac`) + sender `DiscoPublic` (32B) + NaCl nonce (24B) + `crypto_box(payload)`
//! - `0x01` Ping (`version=0, tx_id[12], node_key[32], padding[8]`)
//! - `0x02` Pong (`version=0, tx_id[12], src_ip_v6mapped[16], src_port_be[2]`)
//! - `0x03` CallMeMaybe (`version=0, repeated (ip_v6mapped[16] || port_be[2])`)
//! - Strictly filters out LAN/RFC1918/loopback/link-local/CGNAT endpoints from `CallMeMaybe`
//!   so peers never probe private LAN subnets or trigger macOS Local Network prompts.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::UdpSocket;

use crate::nacl_box::{box_open, try_box_seal};

/// Tailscale Disco packet magic: `"TS💬"` (6 bytes).
pub const DISCO_MAGIC: [u8; 6] = [0x54, 0x53, 0xf0, 0x9f, 0x92, 0xac];

/// Hard cap on endpoints parsed from a single `CallMeMaybe` message to prevent
/// DERP-to-UDP reflection/amplification floods.
pub const MAX_CALL_ME_MAYBE_ENDPOINTS: usize = 8;

const DISCO_TYPE_PING: u8 = 0x01;
const DISCO_TYPE_PONG: u8 = 0x02;
const DISCO_TYPE_CALL_ME_MAYBE: u8 = 0x03;

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoMessage {
    Ping { tx_id: [u8; 12], node_key: [u8; 32] },
    Pong { tx_id: [u8; 12], src: SocketAddr },
    CallMeMaybe { endpoints: Vec<SocketAddr> },
}

pub fn is_disco_packet(pkt: &[u8]) -> bool {
    pkt.len() >= DISCO_MAGIC.len() + 32 + 24 + 16 && pkt[..6] == DISCO_MAGIC
}

/// Filters out private/LAN/loopback/link-local/CGNAT/multicast endpoints and privileged
/// or known UDP reflection/amplification ports before advertising or probing them in
/// `CallMeMaybe` (matches `tailcat.go`'s `allowAdvertisedEndpoint` plus anti-amplification).
pub fn allow_advertised_endpoint(addr: SocketAddr) -> bool {
    let port = addr.port();
    if port < 1024 || matches!(port, 1900 | 5353 | 11211) {
        return false;
    }
    !crate::derp::is_blocked_derp_ip_addr(addr.ip())
}

fn encode_ip16(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    }
}

fn decode_ip16(raw: &[u8]) -> IpAddr {
    let mut b = [0u8; 16];
    b.copy_from_slice(&raw[..16]);
    let v6 = Ipv6Addr::from(b);
    if let Some(v4) = v6.to_ipv4_mapped() {
        IpAddr::V4(v4)
    } else {
        IpAddr::V6(v6)
    }
}

impl DiscoMessage {
    pub fn marshal(&self) -> Vec<u8> {
        match self {
            Self::Ping { tx_id, node_key } => {
                let mut out = Vec::with_capacity(2 + 12 + 32 + 8);
                out.push(DISCO_TYPE_PING);
                out.push(0); // version 0
                out.extend_from_slice(tx_id);
                out.extend_from_slice(node_key);
                out.extend_from_slice(&[0u8; 8]); // padding
                out
            }
            Self::Pong { tx_id, src } => {
                let mut out = Vec::with_capacity(2 + 12 + 16 + 2);
                out.push(DISCO_TYPE_PONG);
                out.push(0);
                out.extend_from_slice(tx_id);
                out.extend_from_slice(&encode_ip16(src.ip()));
                out.extend_from_slice(&src.port().to_be_bytes());
                out
            }
            Self::CallMeMaybe { endpoints } => {
                let mut out = Vec::with_capacity(2 + endpoints.len() * 18);
                out.push(DISCO_TYPE_CALL_ME_MAYBE);
                out.push(0);
                for ep in endpoints {
                    out.extend_from_slice(&encode_ip16(ep.ip()));
                    out.extend_from_slice(&ep.port().to_be_bytes());
                }
                out
            }
        }
    }

    pub fn unmarshal(data: &[u8]) -> Result<Self, String> {
        if data.len() < 2 {
            return Err("disco payload too short".to_string());
        }
        let msg_type = data[0];
        let body = &data[2..];
        match msg_type {
            DISCO_TYPE_PING => {
                if body.len() < 44 {
                    return Err("disco Ping too short".to_string());
                }
                let mut tx_id = [0u8; 12];
                let mut node_key = [0u8; 32];
                tx_id.copy_from_slice(&body[0..12]);
                node_key.copy_from_slice(&body[12..44]);
                Ok(Self::Ping { tx_id, node_key })
            }
            DISCO_TYPE_PONG => {
                if body.len() < 30 {
                    return Err("disco Pong too short".to_string());
                }
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&body[0..12]);
                let ip = decode_ip16(&body[12..28]);
                let port = u16::from_be_bytes([body[28], body[29]]);
                Ok(Self::Pong {
                    tx_id,
                    src: SocketAddr::new(ip, port),
                })
            }
            DISCO_TYPE_CALL_ME_MAYBE => {
                let mut endpoints = Vec::new();
                for chunk in body.chunks_exact(18) {
                    if endpoints.len() >= MAX_CALL_ME_MAYBE_ENDPOINTS {
                        break;
                    }
                    let ip = decode_ip16(&chunk[0..16]);
                    let port = u16::from_be_bytes([chunk[16], chunk[17]]);
                    let sa = SocketAddr::new(ip, port);
                    if (allow_advertised_endpoint(sa) || crate::derp::allow_insecure_tests_env())
                        && !endpoints.contains(&sa)
                    {
                        endpoints.push(sa);
                    }
                }
                Ok(Self::CallMeMaybe { endpoints })
            }
            other => Err(format!("unknown disco message type 0x{other:02x}")),
        }
    }
}

/// Frames and seals a Disco packet (`"TS💬" || my_disco_pub || nonce || nacl_box(...)`),
/// returning an error if `peer_disco_pub` is a low-order Curve25519 point.
pub fn try_seal_disco_packet(
    my_disco_priv: &[u8; 32],
    my_disco_pub: &[u8; 32],
    peer_disco_pub: &[u8; 32],
    msg: &DiscoMessage,
) -> Result<Vec<u8>, String> {
    let mut nonce = [0u8; 24];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| "CSPRNG failure".to_string())?;
    let payload = msg.marshal();
    let boxed = try_box_seal(my_disco_priv, peer_disco_pub, &nonce, &payload)?;
    let mut out = Vec::with_capacity(DISCO_MAGIC.len() + 32 + 24 + boxed.len());
    out.extend_from_slice(&DISCO_MAGIC);
    out.extend_from_slice(my_disco_pub);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&boxed);
    Ok(out)
}

/// Frames and seals a Disco packet (best-effort wrapper; returns empty Vec on low-order key).
pub fn seal_disco_packet(
    my_disco_priv: &[u8; 32],
    my_disco_pub: &[u8; 32],
    peer_disco_pub: &[u8; 32],
    msg: &DiscoMessage,
) -> Vec<u8> {
    try_seal_disco_packet(my_disco_priv, my_disco_pub, peer_disco_pub, msg).unwrap_or_default()
}

/// Parses and authenticates an incoming Disco packet, returning `(sender_disco_pub, DiscoMessage)`.
pub fn open_disco_packet(
    my_disco_priv: &[u8; 32],
    pkt: &[u8],
) -> Result<([u8; 32], DiscoMessage), String> {
    if !is_disco_packet(pkt) {
        return Err("not a valid disco packet".to_string());
    }
    let mut sender_disco_pub = [0u8; 32];
    sender_disco_pub.copy_from_slice(&pkt[6..38]);
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&pkt[38..62]);
    let plaintext = box_open(my_disco_priv, &sender_disco_pub, &nonce, &pkt[62..])?;
    let msg = DiscoMessage::unmarshal(&plaintext)?;
    Ok((sender_disco_pub, msg))
}

// ── RFC 5389 STUN Binding Request / Response ────────────────────────────────

pub fn build_stun_binding_request() -> ([u8; 12], [u8; 20]) {
    let mut tx_id = [0u8; 12];
    SystemRandom::new().fill(&mut tx_id).expect("CSPRNG");
    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    req[2..4].copy_from_slice(&0u16.to_be_bytes());
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);
    (tx_id, req)
}

pub fn parse_stun_binding_response(pkt: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != STUN_BINDING_RESPONSE
        || cookie != STUN_MAGIC_COOKIE
        || &pkt[8..20] != expected_tx_id
        || 20 + msg_len > pkt.len()
    {
        return None;
    }
    let mut pos = 20usize;
    let end = 20 + msg_len;
    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let attr_len = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        let val = &pkt[pos..pos + attr_len];
        if attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS && val.len() >= 8 {
            let family = val[1];
            let xport = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            if family == 0x01 && val.len() >= 8 {
                let cookie_b = STUN_MAGIC_COOKIE.to_be_bytes();
                let ip = Ipv4Addr::new(
                    val[4] ^ cookie_b[0],
                    val[5] ^ cookie_b[1],
                    val[6] ^ cookie_b[2],
                    val[7] ^ cookie_b[3],
                );
                return Some(SocketAddr::new(IpAddr::V4(ip), xport));
            } else if family == 0x02 && val.len() >= 20 {
                let mut mask = [0u8; 16];
                mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                mask[4..16].copy_from_slice(expected_tx_id);
                let mut ip6 = [0u8; 16];
                for i in 0..16 {
                    ip6[i] = val[4 + i] ^ mask[i];
                }
                return Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip6)), xport));
            }
        } else if attr_type == STUN_ATTR_MAPPED_ADDRESS && val.len() >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip = Ipv4Addr::new(val[4], val[5], val[6], val[7]);
            return Some(SocketAddr::new(IpAddr::V4(ip), port));
        }
        pos += (attr_len + 3) & !3; // 4-byte STUN padding
    }
    None
}

/// Sends a quick RFC 5389 STUN probe over `udp` to `stun_addr` to learn our reflexive public WAN
/// `IP:port`. Returns `None` if STUN is unreachable or returns a non-public address.
pub async fn probe_stun_endpoint(udp: &UdpSocket, stun_addr: SocketAddr) -> Option<SocketAddr> {
    let (tx_id, req) = build_stun_binding_request();
    udp.send_to(&req, stun_addr).await.ok()?;
    let mut buf = [0u8; 512];
    let (n, _) = tokio::time::timeout(Duration::from_millis(800), udp.recv_from(&mut buf))
        .await
        .ok()?
        .ok()?;
    let mapped = parse_stun_binding_response(&buf[..n], &tx_id)?;
    allow_advertised_endpoint(mapped).then_some(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor_wire::{derive_deterministic_keys, disco_private_for_node, x25519_public};

    #[test]
    fn disco_seal_open_roundtrip_and_lan_filter() {
        let (priv_a, _) = derive_deterministic_keys("disco-a");
        let (priv_b, _) = derive_deterministic_keys("disco-b");
        let d_priv_a = disco_private_for_node(&priv_a);
        let d_pub_a = x25519_public(&d_priv_a);
        let d_priv_b = disco_private_for_node(&priv_b);
        let d_pub_b = x25519_public(&d_priv_b);

        assert!(!allow_advertised_endpoint("192.168.1.5:3478".parse().unwrap()));
        assert!(!allow_advertised_endpoint("10.0.0.2:3478".parse().unwrap()));
        assert!(!allow_advertised_endpoint("127.0.0.1:3478".parse().unwrap()));
        assert!(!allow_advertised_endpoint("100.64.1.2:3478".parse().unwrap()));
        assert!(allow_advertised_endpoint("198.51.100.9:3478".parse().unwrap()));

        let msg = DiscoMessage::CallMeMaybe {
            endpoints: vec![
                "198.51.100.9:3478".parse().unwrap(),
                "192.168.1.5:3478".parse().unwrap(),
            ],
        };
        let pkt = seal_disco_packet(&d_priv_a, &d_pub_a, &d_pub_b, &msg);
        assert!(is_disco_packet(&pkt));
        let (sender, opened) = open_disco_packet(&d_priv_b, &pkt).unwrap();
        assert_eq!(sender, d_pub_a);
        match opened {
            DiscoMessage::CallMeMaybe { endpoints } => {
                // Private 192.168.1.5 MUST be stripped out on unmarshal!
                assert_eq!(endpoints, vec!["198.51.100.9:3478".parse::<SocketAddr>().unwrap()]);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn stun_xor_mapped_address_parser() {
        let (tx_id, _req) = build_stun_binding_request();
        let mut resp = Vec::new();
        resp.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
        resp.extend_from_slice(&12u16.to_be_bytes()); // 1 attribute (4 hdr + 8 val)
        resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        resp.extend_from_slice(&tx_id);
        // XOR-MAPPED-ADDRESS for 203.0.113.7:3478
        resp.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        resp.extend_from_slice(&8u16.to_be_bytes());
        resp.push(0);
        resp.push(0x01); // IPv4
        let xport = 3478u16 ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        resp.extend_from_slice(&xport.to_be_bytes());
        let cb = STUN_MAGIC_COOKIE.to_be_bytes();
        resp.extend_from_slice(&[203 ^ cb[0], 0 ^ cb[1], 113 ^ cb[2], 7 ^ cb[3]]);

        let parsed = parse_stun_binding_response(&resp, &tx_id).unwrap();
        assert_eq!(parsed, "203.0.113.7:3478".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn call_me_maybe_caps_endpoints_dedups_and_blocks_amplification_ports() {
        assert!(!allow_advertised_endpoint("198.51.100.1:53".parse().unwrap()));
        assert!(!allow_advertised_endpoint("198.51.100.1:123".parse().unwrap()));
        assert!(!allow_advertised_endpoint("198.51.100.1:1900".parse().unwrap()));
        assert!(!allow_advertised_endpoint("198.51.100.1:11211".parse().unwrap()));

        let mut raw_eps = vec![
            "198.51.100.1:53".parse::<SocketAddr>().unwrap(),
            "198.51.100.2:123".parse().unwrap(),
            "198.51.100.3:1900".parse().unwrap(),
            "10.0.0.5:3478".parse().unwrap(),
            "198.51.100.9:3478".parse().unwrap(),
            "198.51.100.9:3478".parse().unwrap(), // duplicate
        ];
        for i in 10u8..210 {
            raw_eps.push(format!("198.51.100.{i}:40000").parse().unwrap());
        }
        let wire = DiscoMessage::CallMeMaybe { endpoints: raw_eps }.marshal();
        match DiscoMessage::unmarshal(&wire).unwrap() {
            DiscoMessage::CallMeMaybe { endpoints } => {
                assert_eq!(endpoints.len(), MAX_CALL_ME_MAYBE_ENDPOINTS);
                assert_eq!(endpoints[0], "198.51.100.9:3478".parse::<SocketAddr>().unwrap());
                assert!(endpoints.iter().all(|ep| ep.port() >= 1024));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
