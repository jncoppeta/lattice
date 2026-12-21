//! Pure-Rust WireGuard (`Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s`) Protocol Implementation.
//!
//! Wire-compatible with the WireGuard whitepaper & `wireguard-go` (Type 1 Initiation,
//! Type 2 Response, Type 4 TransportData) using ONLY zero-CVE audited cryptographic primitives:
//! - `x25519-dalek 3.0.0` (`curve25519-dalek 5.1.0`) for constant-time Curve25519 ECDH
//! - `blake2 0.10.6` for BLAKE2s-256 (Noise hash/HKDF) & BLAKE2s-128 (MAC1)
//! - `ring::aead::CHACHA20_POLY1305` for AEAD transport & handshake encryption
//! - Mandatory 256-bit post-quantum PSK mixing (`Noise_IKpsk2`), monotonic TAI64N handshake
//!   anti-replay, 2048-bit RFC 6479 sliding replay window, and automatic key zeroization.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use blake2::digest::consts::{U16, U32};
use blake2::{Blake2s, Blake2sMac, Digest};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

const CONSTRUCTION: &[u8] = b"Noise_IKpsk2_25519_ChaChaPoly_BLAKE2s";
const IDENTIFIER: &[u8] = b"WireGuard v1 zx2c4 Jason@zx2c4.com";
const LABEL_MAC1: &[u8] = b"mac1----";

pub const WG_TYPE_INITIATION: u8 = 1;
pub const WG_TYPE_RESPONSE: u8 = 2;
pub const WG_TYPE_COOKIE_REPLY: u8 = 3;
pub const WG_TYPE_DATA: u8 = 4;

pub const INITIATION_LEN: usize = 148;
pub const RESPONSE_LEN: usize = 92;
pub const DATA_HEADER_LEN: usize = 16;
pub const AEAD_TAG_LEN: usize = 16;

const REJECT_AFTER_MESSAGES: u64 = u64::MAX - (1 << 13);
pub const REKEY_AFTER_TIME: Duration = Duration::from_secs(120);
pub const REJECT_AFTER_TIME: Duration = Duration::from_secs(180);
const MAX_WG_PLAINTEXT_BYTES: usize = 65_535;

fn blake2s_256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Blake2s::<U32>::new();
    for p in parts {
        h.update(p);
    }
    let res = h.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn blake2s_128_mac(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    use blake2::digest::Mac;
    let mut mac = Blake2sMac::<U16>::new_from_slice(key).expect("32-byte blake2s key");
    mac.update(msg);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&res);
    out
}

fn hmac_blake2s(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() <= 64 {
        k_block[..key.len()].copy_from_slice(key);
    } else {
        let kh = blake2s_256(&[key]);
        k_block[..32].copy_from_slice(&kh);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let inner = blake2s_256(&[&ipad, data]);
    let outer = blake2s_256(&[&opad, &inner]);
    k_block.zeroize();
    ipad.zeroize();
    opad.zeroize();
    outer
}

fn kdf1(key: &[u8; 32], input: &[u8]) -> [u8; 32] {
    let mut tau0 = hmac_blake2s(key, input);
    let tau1 = hmac_blake2s(&tau0, &[0x01]);
    tau0.zeroize();
    tau1
}

fn kdf2(key: &[u8; 32], input: &[u8]) -> ([u8; 32], [u8; 32]) {
    let mut tau0 = hmac_blake2s(key, input);
    let tau1 = hmac_blake2s(&tau0, &[0x01]);
    let mut t2_in = [0u8; 33];
    t2_in[..32].copy_from_slice(&tau1);
    t2_in[32] = 0x02;
    let tau2 = hmac_blake2s(&tau0, &t2_in);
    tau0.zeroize();
    t2_in.zeroize();
    (tau1, tau2)
}

fn kdf3(key: &[u8; 32], input: &[u8]) -> ([u8; 32], [u8; 32], [u8; 32]) {
    let mut tau0 = hmac_blake2s(key, input);
    let tau1 = hmac_blake2s(&tau0, &[0x01]);
    let mut t2_in = [0u8; 33];
    t2_in[..32].copy_from_slice(&tau1);
    t2_in[32] = 0x02;
    let tau2 = hmac_blake2s(&tau0, &t2_in);
    let mut t3_in = [0u8; 33];
    t3_in[..32].copy_from_slice(&tau2);
    t3_in[32] = 0x03;
    let tau3 = hmac_blake2s(&tau0, &t3_in);
    tau0.zeroize();
    t2_in.zeroize();
    t3_in.zeroize();
    (tau1, tau2, tau3)
}

fn dh(priv_key: &[u8; 32], pub_key: &[u8; 32]) -> Result<[u8; 32], String> {
    let secret = StaticSecret::from(*priv_key);
    let public = PublicKey::from(*pub_key);
    let shared = secret.diffie_hellman(&public).to_bytes();
    if shared.iter().all(|&b| b == 0) {
        return Err("WireGuard X25519 produced low-order all-zero shared secret".to_string());
    }
    Ok(shared)
}

fn aead_encrypt(key: &[u8; 32], counter: u64, plaintext: &[u8], ad: &[u8]) -> Vec<u8> {
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key");
    let lsk = LessSafeKey::new(unbound);
    let mut buf = plaintext.to_vec();
    lsk.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(ad),
        &mut buf,
    )
    .expect("AEAD encrypt");
    buf
}

fn aead_decrypt(key: &[u8; 32], counter: u64, ciphertext: &[u8], ad: &[u8]) -> Result<Vec<u8>, String> {
    if ciphertext.len() < AEAD_TAG_LEN {
        return Err("AEAD ciphertext too short".to_string());
    }
    let mut nonce_bytes = [0u8; 12];
    nonce_bytes[4..12].copy_from_slice(&counter.to_le_bytes());
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| "invalid AEAD key")?;
    let lsk = LessSafeKey::new(unbound);
    let mut buf = ciphertext.to_vec();
    let pt = lsk
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(ad),
            &mut buf,
        )
        .map_err(|_| "WireGuard AEAD authentication failed".to_string())?;
    Ok(pt.to_vec())
}

fn tai64n_now() -> [u8; 12] {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let tai_secs = 4_611_686_018_427_387_914u64.wrapping_add(dur.as_secs());
    let nanos = dur.subsec_nanos();
    let mut out = [0u8; 12];
    out[0..8].copy_from_slice(&tai_secs.to_be_bytes());
    out[8..12].copy_from_slice(&nanos.to_be_bytes());
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    SystemRandom::new().fill(&mut buf).expect("CSPRNG");
    buf
}

fn random_u32() -> u32 {
    let b = random_bytes::<4>();
    let v = u32::from_le_bytes(b);
    if v == 0 { 1 } else { v }
}

fn mac1_key_for_pub(peer_pub: &[u8; 32]) -> [u8; 32] {
    blake2s_256(&[LABEL_MAC1, peer_pub])
}

/// 2048-bit RFC 6479 sliding anti-replay window for WireGuard transport packets.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    last_counter: u64,
    initialized: bool,
    bitmap: [u64; 32], // 32 * 64 = 2048 bits
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self {
            last_counter: 0,
            initialized: false,
            bitmap: [0u64; 32],
        }
    }
}

impl ReplayWindow {
    const WINDOW_SIZE: u64 = 2048;

    /// Returns `true` if `counter` is fresh (not a duplicate/too old) and marks it seen.
    pub fn check_and_mark(&mut self, counter: u64) -> bool {
        if counter >= REJECT_AFTER_MESSAGES {
            return false;
        }
        if !self.initialized {
            self.initialized = true;
            self.last_counter = counter;
            self.bitmap[0] = 1;
            return true;
        }
        if counter > self.last_counter {
            let diff = counter - self.last_counter;
            if diff >= Self::WINDOW_SIZE {
                self.bitmap = [0u64; 32];
            } else {
                let word_shift = (diff / 64) as usize;
                let bit_shift = (diff % 64) as u32;
                let mut next = [0u64; 32];
                for i in 0..32 {
                    if i + word_shift < 32 {
                        next[i + word_shift] |= self.bitmap[i] << bit_shift;
                    }
                    if bit_shift > 0 && i + word_shift + 1 < 32 {
                        next[i + word_shift + 1] |= self.bitmap[i] >> (64 - bit_shift);
                    }
                }
                self.bitmap = next;
            }
            self.last_counter = counter;
            self.bitmap[0] |= 1;
            true
        } else {
            let diff = self.last_counter - counter;
            if diff >= Self::WINDOW_SIZE {
                return false;
            }
            let word = (diff / 64) as usize;
            let bit = (diff % 64) as u32;
            if (self.bitmap[word] & (1u64 << bit)) != 0 {
                return false;
            }
            self.bitmap[word] |= 1u64 << bit;
            true
        }
    }
}

#[derive(Clone)]
struct PendingHandshake {
    local_index: u32,
    ephemeral_priv: [u8; 32],
    chaining_key: [u8; 32],
    hash: [u8; 32],
}

impl Drop for PendingHandshake {
    fn drop(&mut self) {
        self.ephemeral_priv.zeroize();
        self.chaining_key.zeroize();
        self.hash.zeroize();
    }
}

pub struct TransportKeys {
    pub local_index: u32,
    pub remote_index: u32,
    send_key: [u8; 32],
    recv_key: [u8; 32],
    send_counter: u64,
    replay: ReplayWindow,
    pub established_at: Instant,
}

impl Drop for TransportKeys {
    fn drop(&mut self) {
        self.send_key.zeroize();
        self.recv_key.zeroize();
    }
}

/// Complete WireGuard `Noise_IKpsk2` state machine for one peer relationship.
pub struct WgPeerTunnel {
    local_priv: [u8; 32],
    local_pub: [u8; 32],
    peer_pub: [u8; 32],
    psk: [u8; 32],
    pending: Option<PendingHandshake>,
    current: Option<TransportKeys>,
    /// Responder-staged rekey session (WireGuard §5.3/§6.2): promoted to `current`
    /// ONLY when the initiator sends its first valid encrypted `WG_TYPE_DATA` packet
    /// under the new key, preventing dropped responses or forged initiations from
    /// clobbering a live established session!
    next_recv: Option<TransportKeys>,
    previous: Option<TransportKeys>,
    last_tai64n: Option<[u8; 12]>,
}

impl Drop for WgPeerTunnel {
    fn drop(&mut self) {
        self.local_priv.zeroize();
        self.psk.zeroize();
    }
}

impl WgPeerTunnel {
    pub fn new(local_priv: [u8; 32], peer_pub: [u8; 32], psk: [u8; 32]) -> Result<Self, String> {
        if psk.iter().all(|&b| b == 0) {
            return Err("WireGuard Noise_IKpsk2 requires a non-zero 256-bit PSK".to_string());
        }
        let local_pub = crate::cbor_wire::x25519_public(&local_priv);
        Ok(Self {
            local_priv,
            local_pub,
            peer_pub,
            psk,
            pending: None,
            current: None,
            next_recv: None,
            previous: None,
            last_tai64n: None,
        })
    }

    pub fn peer_pub(&self) -> [u8; 32] {
        self.peer_pub
    }

    pub fn is_established(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|k| k.established_at.elapsed() < REJECT_AFTER_TIME)
    }

    /// Returns `true` when the active session should initiate a fresh `Noise_IKpsk2` rekey
    /// (WireGuard whitepaper §6.2: `REKEY_AFTER_TIME = 120s`).
    pub fn needs_rekey(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(|k| k.established_at.elapsed() >= REKEY_AFTER_TIME)
    }

    pub fn local_index(&self) -> Option<u32> {
        self.current
            .as_ref()
            .map(|c| c.local_index)
            .or_else(|| self.next_recv.as_ref().map(|n| n.local_index))
            .or_else(|| self.pending.as_ref().map(|p| p.local_index))
    }

    pub fn next_index(&self) -> Option<u32> {
        self.next_recv.as_ref().map(|n| n.local_index)
    }

    pub fn previous_index(&self) -> Option<u32> {
        self.previous.as_ref().map(|p| p.local_index)
    }

    /// Creates a 148-byte WireGuard Type 1 `HandshakeInitiation` packet.
    pub fn format_handshake_initiation(&mut self) -> Result<Vec<u8>, String> {
        let mut ci = blake2s_256(&[CONSTRUCTION]);
        let mut hi = blake2s_256(&[&ci, IDENTIFIER]);
        hi = blake2s_256(&[&hi, &self.peer_pub]);

        let e_priv = crate::cbor_wire::clamp_curve25519(random_bytes::<32>());
        let e_pub = crate::cbor_wire::x25519_public(&e_priv);
        ci = kdf1(&ci, &e_pub);
        hi = blake2s_256(&[&hi, &e_pub]);

        let mut dh_es = dh(&e_priv, &self.peer_pub)?;
        let (next_ci, mut k1) = kdf2(&ci, &dh_es);
        dh_es.zeroize();
        ci = next_ci;

        let enc_static = aead_encrypt(&k1, 0, &self.local_pub, &hi);
        k1.zeroize();
        hi = blake2s_256(&[&hi, &enc_static]);

        let mut dh_ss = dh(&self.local_priv, &self.peer_pub)?;
        let (next_ci, mut k2) = kdf2(&ci, &dh_ss);
        dh_ss.zeroize();
        ci = next_ci;

        let ts = tai64n_now();
        let enc_ts = aead_encrypt(&k2, 0, &ts, &hi);
        k2.zeroize();
        hi = blake2s_256(&[&hi, &enc_ts]);

        let sender_idx = random_u32();
        let mut msg = Vec::with_capacity(INITIATION_LEN);
        msg.extend_from_slice(&[WG_TYPE_INITIATION, 0, 0, 0]);
        msg.extend_from_slice(&sender_idx.to_le_bytes());
        msg.extend_from_slice(&e_pub);
        msg.extend_from_slice(&enc_static);
        msg.extend_from_slice(&enc_ts);

        let mac1_key = mac1_key_for_pub(&self.peer_pub);
        let mac1 = blake2s_128_mac(&mac1_key, &msg);
        msg.extend_from_slice(&mac1);
        msg.extend_from_slice(&[0u8; 16]); // mac2 (zero unless cookie active)
        debug_assert_eq!(msg.len(), INITIATION_LEN);

        self.pending = Some(PendingHandshake {
            local_index: sender_idx,
            ephemeral_priv: e_priv,
            chaining_key: ci,
            hash: hi,
        });
        Ok(msg)
    }

    /// Consumes a 148-byte Type 1 `HandshakeInitiation` (Responder side) and produces a 92-byte
    /// Type 2 `HandshakeResponse`, installing transport keys immediately.
    pub fn consume_initiation_and_build_response(&mut self, msg: &[u8]) -> Result<Vec<u8>, String> {
        if msg.len() != INITIATION_LEN || msg[0] != WG_TYPE_INITIATION {
            return Err("invalid WireGuard HandshakeInitiation packet".to_string());
        }
        // Verify MAC1
        let mac1_key = mac1_key_for_pub(&self.local_pub);
        let expected_mac1 = blake2s_128_mac(&mac1_key, &msg[..116]);
        if !lattice_core::constant_time_eq(&msg[116..132], &expected_mac1) {
            return Err("WireGuard HandshakeInitiation MAC1 verification failed".to_string());
        }

        let sender_idx = u32::from_le_bytes([msg[4], msg[5], msg[6], msg[7]]);
        let mut e_pub = [0u8; 32];
        e_pub.copy_from_slice(&msg[8..40]);
        let enc_static = &msg[40..88];
        let enc_ts = &msg[88..116];

        let mut cr = Zeroizing::new(blake2s_256(&[CONSTRUCTION]));
        let mut hr = blake2s_256(&[&*cr, IDENTIFIER]);
        hr = blake2s_256(&[&hr, &self.local_pub]);
        *cr = kdf1(&cr, &e_pub);
        hr = blake2s_256(&[&hr, &e_pub]);

        let dh_se = Zeroizing::new(dh(&self.local_priv, &e_pub)?);
        let (next_cr, k1_raw) = kdf2(&cr, &*dh_se);
        let k1 = Zeroizing::new(k1_raw);
        *cr = next_cr;

        let peer_static_vec = aead_decrypt(&k1, 0, enc_static, &hr)?;
        if peer_static_vec.len() != 32 || !lattice_core::constant_time_eq(&peer_static_vec, &self.peer_pub) {
            return Err("WireGuard HandshakeInitiation static key mismatch".to_string());
        }
        hr = blake2s_256(&[&hr, enc_static]);

        let dh_ss = Zeroizing::new(dh(&self.local_priv, &self.peer_pub)?);
        let (next_cr, k2_raw) = kdf2(&cr, &*dh_ss);
        let k2 = Zeroizing::new(k2_raw);
        *cr = next_cr;

        let ts_vec = aead_decrypt(&k2, 0, enc_ts, &hr)?;
        if ts_vec.len() != 12 {
            return Err("invalid TAI64N timestamp length".to_string());
        }
        let mut ts = [0u8; 12];
        ts.copy_from_slice(&ts_vec);
        if let Some(prev_ts) = self.last_tai64n
            && ts <= prev_ts
        {
            return Err("WireGuard HandshakeInitiation replayed TAI64N timestamp".to_string());
        }
        self.last_tai64n = Some(ts);
        hr = blake2s_256(&[&hr, enc_ts]);

        // Build Type 2 Response (mixing Noise_IKpsk2 PSK!)
        let r_ephem_priv = Zeroizing::new(crate::cbor_wire::clamp_curve25519(random_bytes::<32>()));
        let r_ephem_pub = crate::cbor_wire::x25519_public(&r_ephem_priv);
        *cr = kdf1(&cr, &r_ephem_pub);
        hr = blake2s_256(&[&hr, &r_ephem_pub]);

        let dh_ee = Zeroizing::new(dh(&r_ephem_priv, &e_pub)?);
        *cr = kdf1(&cr, &*dh_ee);

        let dh_es = Zeroizing::new(dh(&r_ephem_priv, &self.peer_pub)?);
        *cr = kdf1(&cr, &*dh_es);

        let (next_cr, tau_raw, k3_raw) = kdf3(&cr, &self.psk);
        let tau = Zeroizing::new(tau_raw);
        let k3 = Zeroizing::new(k3_raw);
        *cr = next_cr;
        hr = blake2s_256(&[&hr, &*tau]);

        let enc_nothing = aead_encrypt(&k3, 0, &[], &hr);

        let local_idx = random_u32();
        let mut resp = Vec::with_capacity(RESPONSE_LEN);
        resp.extend_from_slice(&[WG_TYPE_RESPONSE, 0, 0, 0]);
        resp.extend_from_slice(&local_idx.to_le_bytes());
        resp.extend_from_slice(&sender_idx.to_le_bytes());
        resp.extend_from_slice(&r_ephem_pub);
        resp.extend_from_slice(&enc_nothing);

        let peer_mac1_key = mac1_key_for_pub(&self.peer_pub);
        let mac1 = blake2s_128_mac(&peer_mac1_key, &resp);
        resp.extend_from_slice(&mac1);
        resp.extend_from_slice(&[0u8; 16]);
        debug_assert_eq!(resp.len(), RESPONSE_LEN);

        // Derive transport keys: (T_init_send = responder_recv, T_resp_send = responder_send)
        let (recv_key, send_key) = kdf2(&cr, &[]);
        let new_keys = TransportKeys {
            local_index: local_idx,
            remote_index: sender_idx,
            send_key,
            recv_key,
            send_counter: 0,
            replay: ReplayWindow::default(),
            established_at: Instant::now(),
        };
        if self.current.is_some() {
            // WireGuard §5.3/§6.2: do NOT overwrite an active established session until
            // the initiator confirms the new key with its first decrypted TransportData!
            self.next_recv = Some(new_keys);
        } else {
            self.current = Some(new_keys);
        }
        Ok(resp)
    }

    /// Consumes a 92-byte Type 2 `HandshakeResponse` (Initiator side) and installs transport keys.
    pub fn consume_handshake_response(&mut self, msg: &[u8]) -> Result<(), String> {
        if msg.len() != RESPONSE_LEN || msg[0] != WG_TYPE_RESPONSE {
            return Err("invalid WireGuard HandshakeResponse packet".to_string());
        }
        let mac1_key = mac1_key_for_pub(&self.local_pub);
        let expected_mac1 = blake2s_128_mac(&mac1_key, &msg[..60]);
        if !lattice_core::constant_time_eq(&msg[60..76], &expected_mac1) {
            return Err("WireGuard HandshakeResponse MAC1 verification failed".to_string());
        }

        let Some(pending) = self.pending.as_ref() else {
            return Err("unexpected WireGuard HandshakeResponse with no pending initiation".to_string());
        };
        let remote_idx = u32::from_le_bytes([msg[4], msg[5], msg[6], msg[7]]);
        let receiver_idx = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
        if receiver_idx != pending.local_index {
            return Err("WireGuard HandshakeResponse receiver index mismatch".to_string());
        }
        let mut r_ephem_pub = [0u8; 32];
        r_ephem_pub.copy_from_slice(&msg[12..44]);
        let enc_nothing = &msg[44..60];

        let mut ci = Zeroizing::new(pending.chaining_key);
        let mut hi = pending.hash;
        *ci = kdf1(&ci, &r_ephem_pub);
        hi = blake2s_256(&[&hi, &r_ephem_pub]);

        let dh_ee = Zeroizing::new(dh(&pending.ephemeral_priv, &r_ephem_pub)?);
        *ci = kdf1(&ci, &*dh_ee);

        let dh_se = Zeroizing::new(dh(&self.local_priv, &r_ephem_pub)?);
        *ci = kdf1(&ci, &*dh_se);

        let (next_ci, tau_raw, k3_raw) = kdf3(&ci, &self.psk);
        let tau = Zeroizing::new(tau_raw);
        let k3 = Zeroizing::new(k3_raw);
        *ci = next_ci;
        hi = blake2s_256(&[&hi, &*tau]);

        let dec = aead_decrypt(&k3, 0, enc_nothing, &hi)
            .map_err(|_| "WireGuard Noise_IKpsk2 PSK/handshake verification failed".to_string())?;
        if !dec.is_empty() {
            return Err("WireGuard HandshakeResponse encrypted payload non-empty".to_string());
        }

        let (send_key, recv_key) = kdf2(&ci, &[]);
        let local_idx = pending.local_index;
        self.pending = None;
        self.previous = self.current.take();
        self.current = Some(TransportKeys {
            local_index: local_idx,
            remote_index: remote_idx,
            send_key,
            recv_key,
            send_counter: 0,
            replay: ReplayWindow::default(),
            established_at: Instant::now(),
        });
        Ok(())
    }

    /// Encrypts an IPv6 packet (or empty keepalive) into a WireGuard Type 4 `TransportData` packet.
    pub fn encapsulate(&mut self, ip_packet: &[u8]) -> Result<Vec<u8>, String> {
        if ip_packet.len() > MAX_WG_PLAINTEXT_BYTES {
            return Err("WireGuard payload exceeds 65535 byte maximum".to_string());
        }
        let keys = self
            .current
            .as_mut()
            .ok_or_else(|| "WireGuard tunnel not yet established".to_string())?;
        if keys.established_at.elapsed() >= REJECT_AFTER_TIME {
            return Err("WireGuard session expired (REJECT_AFTER_TIME); rekey required".to_string());
        }
        if keys.send_counter >= REJECT_AFTER_MESSAGES {
            return Err("WireGuard session counter exhausted; rekey required".to_string());
        }
        let counter = keys.send_counter;
        keys.send_counter += 1;

        // WireGuard pads plaintext to a multiple of 16 bytes (optional per spec; exact length preserved by IPv6 header)
        let ct = aead_encrypt(&keys.send_key, counter, ip_packet, &[]);
        let mut pkt = Vec::with_capacity(DATA_HEADER_LEN + ct.len());
        pkt.extend_from_slice(&[WG_TYPE_DATA, 0, 0, 0]);
        pkt.extend_from_slice(&keys.remote_index.to_le_bytes());
        pkt.extend_from_slice(&counter.to_le_bytes());
        pkt.extend_from_slice(&ct);
        Ok(pkt)
    }

    /// Decrypts a WireGuard Type 4 `TransportData` packet, enforcing RFC 6479 replay protection.
    pub fn decapsulate(&mut self, pkt: &[u8]) -> Result<Vec<u8>, String> {
        if pkt.len() < DATA_HEADER_LEN + AEAD_TAG_LEN || pkt[0] != WG_TYPE_DATA {
            return Err("invalid WireGuard TransportData packet".to_string());
        }
        let receiver_idx = u32::from_le_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        let counter = u64::from_le_bytes([
            pkt[8], pkt[9], pkt[10], pkt[11], pkt[12], pkt[13], pkt[14], pkt[15],
        ]);
        let ct = &pkt[DATA_HEADER_LEN..];

        let (pt, promote_next) =
            if let Some(k) = self.current.as_mut().filter(|k| k.local_index == receiver_idx) {
                if k.established_at.elapsed() >= REJECT_AFTER_TIME {
                    return Err("WireGuard transport key expired (REJECT_AFTER_TIME)".to_string());
                }
                let pt = aead_decrypt(&k.recv_key, counter, ct, &[])?;
                if !k.replay.check_and_mark(counter) {
                    return Err(format!("WireGuard replayed packet counter {counter}"));
                }
                (pt, false)
            } else if let Some(k) = self
                .next_recv
                .as_mut()
                .filter(|k| k.local_index == receiver_idx)
            {
                if k.established_at.elapsed() >= REJECT_AFTER_TIME {
                    return Err("WireGuard staged rekey expired (REJECT_AFTER_TIME)".to_string());
                }
                let pt = aead_decrypt(&k.recv_key, counter, ct, &[])?;
                if !k.replay.check_and_mark(counter) {
                    return Err(format!("WireGuard replayed packet counter {counter}"));
                }
                (pt, true)
            } else if let Some(k) = self
                .previous
                .as_mut()
                .filter(|k| k.local_index == receiver_idx)
            {
                if k.established_at.elapsed() >= REJECT_AFTER_TIME {
                    return Err("WireGuard previous transport key expired (REJECT_AFTER_TIME)".to_string());
                }
                let pt = aead_decrypt(&k.recv_key, counter, ct, &[])?;
                if !k.replay.check_and_mark(counter) {
                    return Err(format!("WireGuard replayed packet counter {counter}"));
                }
                (pt, false)
            } else {
                return Err(format!("unknown WireGuard receiver index {receiver_idx}"));
            };
        if promote_next
            && let Some(confirmed) = self.next_recv.take()
        {
            self.previous = self.current.take();
            self.current = Some(confirmed);
        }
        Ok(pt)
    }
}

/// Extracts the static peer public key from a Type 1 `HandshakeInitiation` packet by decrypting
/// only the `encrypted_static` field (used by a multi-peer server before looking up `WgPeerTunnel`).
pub fn peek_initiation_sender_pubkey(local_priv: &[u8; 32], msg: &[u8]) -> Result<[u8; 32], String> {
    if msg.len() != INITIATION_LEN || msg[0] != WG_TYPE_INITIATION {
        return Err("invalid HandshakeInitiation length/type".to_string());
    }
    let local_pub = crate::cbor_wire::x25519_public(local_priv);
    let mac1_key = mac1_key_for_pub(&local_pub);
    let expected_mac1 = blake2s_128_mac(&mac1_key, &msg[..116]);
    if !lattice_core::constant_time_eq(&msg[116..132], &expected_mac1) {
        return Err("HandshakeInitiation MAC1 failed".to_string());
    }
    let mut e_pub = [0u8; 32];
    e_pub.copy_from_slice(&msg[8..40]);
    let enc_static = &msg[40..88];

    let mut cr = Zeroizing::new(blake2s_256(&[CONSTRUCTION]));
    let mut hr = blake2s_256(&[&*cr, IDENTIFIER]);
    hr = blake2s_256(&[&hr, &local_pub]);
    *cr = kdf1(&cr, &e_pub);
    hr = blake2s_256(&[&hr, &e_pub]);

    let dh_se = Zeroizing::new(dh(local_priv, &e_pub)?);
    let (_next_cr, k1_raw) = kdf2(&cr, &*dh_se);
    let k1 = Zeroizing::new(k1_raw);

    let peer_static = Zeroizing::new(aead_decrypt(&k1, 0, enc_static, &hr)?);
    let mut out = [0u8; 32];
    if peer_static.len() != 32 {
        return Err("decrypted static pubkey wrong length".to_string());
    }
    out.copy_from_slice(&peer_static);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor_wire::{derive_deterministic_keys, x25519_public};

    #[test]
    fn wireguard_noise_ikpsk2_full_handshake_and_replay_defense() {
        let (srv_priv, psk) = derive_deterministic_keys("wg-srv-seed");
        let (cli_priv, _) = derive_deterministic_keys("wg-cli-seed");
        let srv_pub = x25519_public(&srv_priv);
        let cli_pub = x25519_public(&cli_priv);

        let mut client = WgPeerTunnel::new(cli_priv, srv_pub, psk).unwrap();
        let mut server = WgPeerTunnel::new(srv_priv, cli_pub, psk).unwrap();

        // 1. Handshake Initiation -> peek -> Response -> Complete
        let init_pkt = client.format_handshake_initiation().unwrap();
        assert_eq!(init_pkt.len(), INITIATION_LEN);
        let peeked = peek_initiation_sender_pubkey(&srv_priv, &init_pkt).unwrap();
        assert_eq!(peeked, cli_pub);

        let resp_pkt = server.consume_initiation_and_build_response(&init_pkt).unwrap();
        assert_eq!(resp_pkt.len(), RESPONSE_LEN);
        client.consume_handshake_response(&resp_pkt).unwrap();
        assert!(client.is_established());
        assert!(server.is_established());

        // 2. Replaying the exact same initiation MUST fail TAI64N monotonicity check
        assert!(server.consume_initiation_and_build_response(&init_pkt).is_err());

        // 3. Bidirectional transport encryption
        let c2s = client.encapsulate(b"hello over wireguard noise_ikpsk2").unwrap();
        assert_eq!(server.decapsulate(&c2s).unwrap(), b"hello over wireguard noise_ikpsk2");

        let s2c = server.encapsulate(b"reply from pure-rust server").unwrap();
        assert_eq!(client.decapsulate(&s2c).unwrap(), b"reply from pure-rust server");

        // 4. Replaying transport packet MUST fail sliding replay window
        assert!(server.decapsulate(&c2s).is_err());

        // 5. Tampering with transport ciphertext MUST fail AEAD
        let mut tampered = client.encapsulate(b"integrity test").unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        assert!(server.decapsulate(&tampered).is_err());
    }

    #[test]
    fn wireguard_wrong_psk_is_rejected() {
        let (srv_priv, psk_a) = derive_deterministic_keys("wg-srv-psk-a");
        let (cli_priv, psk_b) = derive_deterministic_keys("wg-cli-psk-b");
        let srv_pub = x25519_public(&srv_priv);
        let cli_pub = x25519_public(&cli_priv);

        let mut client = WgPeerTunnel::new(cli_priv, srv_pub, psk_b).unwrap();
        let mut server = WgPeerTunnel::new(srv_priv, cli_pub, psk_a).unwrap();

        let init = client.format_handshake_initiation().unwrap();
        let resp = server.consume_initiation_and_build_response(&init).unwrap();
        assert!(
            client.consume_handshake_response(&resp).is_err(),
            "mismatched 256-bit PSK MUST fail Noise_IKpsk2 handshake verification"
        );
    }

    #[test]
    fn wireguard_seamless_rekey_preserves_in_flight_previous_packets() {
        let (srv_priv, psk) = derive_deterministic_keys("wg-rekey-srv");
        let (cli_priv, _) = derive_deterministic_keys("wg-rekey-cli");
        let srv_pub = x25519_public(&srv_priv);
        let cli_pub = x25519_public(&cli_priv);

        let mut client = WgPeerTunnel::new(cli_priv, srv_pub, psk).unwrap();
        let mut server = WgPeerTunnel::new(srv_priv, cli_pub, psk).unwrap();

        let init1 = client.format_handshake_initiation().unwrap();
        let resp1 = server.consume_initiation_and_build_response(&init1).unwrap();
        client.consume_handshake_response(&resp1).unwrap();

        // Packet encrypted under generation 1 (still in-flight across network)
        let inflight_gen1 = client.encapsulate(b"in-flight-gen1").unwrap();

        // Trigger generation 2 rekey
        std::thread::sleep(Duration::from_millis(2)); // distinct TAI64N nanos
        let init2 = client.format_handshake_initiation().unwrap();
        let resp2 = server.consume_initiation_and_build_response(&init2).unwrap();
        client.consume_handshake_response(&resp2).unwrap();

        // Both the delayed gen-1 packet AND new gen-2 packets MUST decrypt cleanly!
        assert_eq!(server.decapsulate(&inflight_gen1).unwrap(), b"in-flight-gen1");
        let gen2 = client.encapsulate(b"fresh-gen2").unwrap();
        assert_eq!(server.decapsulate(&gen2).unwrap(), b"fresh-gen2");
        assert!(server.previous_index().is_some());
    }

    #[test]
    fn responder_rekey_initiation_does_not_clobber_active_session_until_confirmed() {
        let (srv_priv, psk) = derive_deterministic_keys("wg-noclub-srv");
        let (cli_priv, _) = derive_deterministic_keys("wg-noclub-cli");
        let srv_pub = x25519_public(&srv_priv);
        let cli_pub = x25519_public(&cli_priv);

        let mut client = WgPeerTunnel::new(cli_priv, srv_pub, psk).unwrap();
        let mut server = WgPeerTunnel::new(srv_priv, cli_pub, psk).unwrap();

        // Establish gen 1
        let init1 = client.format_handshake_initiation().unwrap();
        let resp1 = server.consume_initiation_and_build_response(&init1).unwrap();
        client.consume_handshake_response(&resp1).unwrap();

        // Client sends gen-2 initiation, server builds resp2, BUT resp2 is DROPPED in transit!
        std::thread::sleep(Duration::from_millis(2));
        let init2 = client.format_handshake_initiation().unwrap();
        let _dropped_resp2 = server.consume_initiation_and_build_response(&init2).unwrap();
        assert!(server.next_index().is_some());

        // Server MUST still encrypt outbound packets under gen 1 so client can decrypt them!
        let srv_msg = server.encapsulate(b"still-gen1-alive").unwrap();
        assert_eq!(
            client.decapsulate(&srv_msg).unwrap(),
            b"still-gen1-alive",
            "dropped rekey response MUST NOT stall active gen-1 session"
        );
    }
}
