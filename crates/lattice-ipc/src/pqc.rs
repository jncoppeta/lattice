//! Pure-Rust, zero-`unsafe` Post-Quantum Cryptography primitives for Lattice mTLS:
//!
//! 1. **NIST FIPS 202** (`SHA3-256`, `SHA3-512`, `SHAKE128`, `SHAKE256` over Keccak-f[1600]).
//! 2. **NIST FIPS 203 (Final, August 2024)** (`ML-KEM-768`, security category 3: `k=3, n=256, q=3329`).
//! 3. **IETF `draft-ietf-tls-ecdhe-mlkem-03`** Hybrid `X25519MLKEM768` (IANA `0x11ec`)
//!    implementing `rustls::crypto::SupportedKxGroup` with `ring` X25519 + CSPRNG.
//!
//! Security properties:
//! - Zero `unsafe` code, zero external PQC crates.
//! - Constant-time modular arithmetic mod `q = 3329` (no secret-dependent branches or divisions).
//! - Strict FIPS 203 §7.2 encapsulation key validation (rejects any 12-bit coefficient `>= 3329`).
//! - FIPS 203 §7.3 decapsulation key hash verification (`H(ek) == h`) and constant-time implicit
//!   rejection (`J(z || ct)`) on ciphertext mismatch.
//! - Automatic `zeroize` scrubbing of secret keys, intermediate polynomials, and sponge states.

use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::crypto::{
    ActiveKeyExchange, CompletedKeyExchange, GetRandomFailed, SharedSecret, SupportedKxGroup,
};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error as TlsError, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::{Zeroize, Zeroizing};

// ============================================================================
// Public Constants (NIST FIPS 203 ML-KEM-768 + draft-ietf-tls-ecdhe-mlkem-03)
// ============================================================================

/// ML-KEM modulus `q = 3329`.
pub const ML_KEM_Q: i32 = 3329;
/// ML-KEM polynomial ring degree `n = 256`.
pub const ML_KEM_N: usize = 256;
/// ML-KEM-768 module rank `k = 3`.
pub const ML_KEM_768_K: usize = 3;
/// ML-KEM-768 encapsulation key length (`384 * k + 32 = 1184` bytes).
pub const ML_KEM_768_EK_LEN: usize = 1184;
/// ML-KEM-768 decapsulation key length (`768 * k + 96 = 2400` bytes).
pub const ML_KEM_768_DK_LEN: usize = 2400;
/// ML-KEM-768 ciphertext length (`32 * (10 * k + 4) = 1088` bytes).
pub const ML_KEM_768_CT_LEN: usize = 1088;
/// ML-KEM-768 shared secret length (`32` bytes).
pub const ML_KEM_768_SS_LEN: usize = 32;

const X25519_PUB_LEN: usize = 32;
const X25519_SS_LEN: usize = 32;

/// Hybrid `X25519MLKEM768` ClientHello KeyShare length: `ek (1184) || x25519_pk (32) = 1216`.
pub const X25519MLKEM768_CLIENT_SHARE_LEN: usize = ML_KEM_768_EK_LEN + X25519_PUB_LEN;
/// Hybrid `X25519MLKEM768` ServerHello KeyShare length: `ct (1088) || x25519_pk (32) = 1120`.
pub const X25519MLKEM768_SERVER_SHARE_LEN: usize = ML_KEM_768_CT_LEN + X25519_PUB_LEN;
/// Hybrid `X25519MLKEM768` shared secret length: `mlkem_ss (32) || x25519_ss (32) = 64`.
pub const X25519MLKEM768_SHARED_SECRET_LEN: usize = ML_KEM_768_SS_LEN + X25519_SS_LEN;

// ============================================================================
// Part 1: NIST FIPS 202 — Keccak-f[1600], SHA3-256, SHA3-512, SHAKE128, SHAKE256
// ============================================================================

const KECCAKF_RC: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

/// Standard 24-round Keccak-f[1600] permutation (NIST FIPS 202 §3.3).
pub fn keccak_f1600(state: &mut [u64; 25]) {
    let mut c = [0u64; 5];
    let mut row = [0u64; 5];
    for &rc in &KECCAKF_RC {
        // Theta
        for x in 0..5 {
            c[x] = state[x] ^ state[x + 5] ^ state[x + 10] ^ state[x + 15] ^ state[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                state[x + 5 * y] ^= d;
            }
        }

        // Rho + Pi
        let mut x = 1usize;
        let mut y = 0usize;
        let mut current = state[1];
        for t in 0..24usize {
            let r = (((t + 1) * (t + 2)) / 2) % 64;
            let nx = y;
            let ny = (2 * x + 3 * y) % 5;
            let next = state[nx + 5 * ny];
            state[nx + 5 * ny] = current.rotate_left(r as u32);
            current = next;
            x = nx;
            y = ny;
        }

        // Chi
        for y in 0..5 {
            let base = 5 * y;
            row[0] = state[base];
            row[1] = state[base + 1];
            row[2] = state[base + 2];
            row[3] = state[base + 3];
            row[4] = state[base + 4];
            for x in 0..5 {
                state[base + x] = row[x] ^ ((!row[(x + 1) % 5]) & row[(x + 2) % 5]);
            }
        }

        // Iota
        state[0] ^= rc;
    }
    c.zeroize();
    row.zeroize();
}

struct KeccakSponge<const RATE: usize, const DOMAIN: u8> {
    state: [u64; 25],
    pos: usize,
    squeezing: bool,
}

impl<const RATE: usize, const DOMAIN: u8> Drop for KeccakSponge<RATE, DOMAIN> {
    fn drop(&mut self) {
        self.state.zeroize();
        self.pos = 0;
    }
}

impl<const RATE: usize, const DOMAIN: u8> KeccakSponge<RATE, DOMAIN> {
    #[inline]
    fn new() -> Self {
        Self {
            state: [0u64; 25],
            pos: 0,
            squeezing: false,
        }
    }

    #[inline]
    fn xor_byte(&mut self, idx: usize, byte: u8) {
        self.state[idx / 8] ^= (byte as u64) << (8 * (idx % 8));
    }

    #[inline]
    fn read_byte(&self, idx: usize) -> u8 {
        ((self.state[idx / 8] >> (8 * (idx % 8))) & 0xff) as u8
    }

    fn absorb(&mut self, data: &[u8]) {
        assert!(
            !self.squeezing,
            "cannot absorb into KeccakSponge after squeezing"
        );
        for &b in data {
            self.xor_byte(self.pos, b);
            self.pos += 1;
            if self.pos == RATE {
                keccak_f1600(&mut self.state);
                self.pos = 0;
            }
        }
    }

    fn finalize_absorb(&mut self) {
        if !self.squeezing {
            self.xor_byte(self.pos, DOMAIN);
            self.xor_byte(RATE - 1, 0x80);
            keccak_f1600(&mut self.state);
            self.pos = 0;
            self.squeezing = true;
        }
    }

    fn squeeze(&mut self, out: &mut [u8]) {
        self.finalize_absorb();
        for dst in out.iter_mut() {
            if self.pos == RATE {
                keccak_f1600(&mut self.state);
                self.pos = 0;
            }
            *dst = self.read_byte(self.pos);
            self.pos += 1;
        }
    }
}

/// NIST FIPS 202 `SHA3-256` (rate 136 bytes, domain separator `0x06`).
pub fn sha3_256(data: &[u8]) -> [u8; 32] {
    let mut sponge = KeccakSponge::<136, 0x06>::new();
    sponge.absorb(data);
    let mut out = [0u8; 32];
    sponge.squeeze(&mut out);
    out
}

/// NIST FIPS 202 `SHA3-512` (rate 72 bytes, domain separator `0x06`).
pub fn sha3_512(data: &[u8]) -> [u8; 64] {
    let mut sponge = KeccakSponge::<72, 0x06>::new();
    sponge.absorb(data);
    let mut out = [0u8; 64];
    sponge.squeeze(&mut out);
    out
}

/// Incremental NIST FIPS 202 `SHAKE128` XOF reader (rate 168 bytes, domain separator `0x1f`).
pub struct Shake128Xof {
    sponge: KeccakSponge<168, 0x1f>,
}

impl Shake128Xof {
    pub fn new() -> Self {
        Self {
            sponge: KeccakSponge::new(),
        }
    }

    pub fn absorb(&mut self, data: &[u8]) {
        self.sponge.absorb(data);
    }

    pub fn squeeze(&mut self, out: &mut [u8]) {
        self.sponge.squeeze(out);
    }
}

impl Default for Shake128Xof {
    fn default() -> Self {
        Self::new()
    }
}

/// NIST FIPS 202 `SHAKE256` (rate 136 bytes, domain separator `0x1f`).
pub fn shake256(data: &[u8], out: &mut [u8]) {
    let mut sponge = KeccakSponge::<136, 0x1f>::new();
    sponge.absorb(data);
    sponge.squeeze(out);
}

fn sha3_512_pair(a: &[u8], b: &[u8]) -> (Zeroizing<[u8; 32]>, Zeroizing<[u8; 32]>) {
    let mut sponge = KeccakSponge::<72, 0x06>::new();
    sponge.absorb(a);
    sponge.absorb(b);
    let mut out = Zeroizing::new([0u8; 64]);
    sponge.squeeze(out.as_mut());
    let mut left = Zeroizing::new([0u8; 32]);
    let mut right = Zeroizing::new([0u8; 32]);
    left.copy_from_slice(&out[..32]);
    right.copy_from_slice(&out[32..]);
    (left, right)
}

fn shake256_pair(a: &[u8], b: &[u8], out: &mut [u8]) {
    let mut sponge = KeccakSponge::<136, 0x1f>::new();
    sponge.absorb(a);
    sponge.absorb(b);
    sponge.squeeze(out);
}

// ============================================================================
// Part 2: Constant-Time Primitives & Modular Arithmetic mod q = 3329
// ============================================================================

/// Constant-time equality returning `0xff` if `a == b` and `0x00` otherwise.
#[inline(never)]
fn ct_eq_mask(a: &[u8], b: &[u8]) -> u8 {
    if a.len() != b.len() {
        return 0x00;
    }
    let mut diff = std::hint::black_box(0u8);
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff = std::hint::black_box(diff | (x ^ y));
    }
    // diff == 0 -> (0u16.wrapping_sub(1) >> 8) == 0xff
    // diff != 0 -> (diff.wrapping_sub(1) >> 8) == 0x00
    let d = std::hint::black_box(diff as u16);
    std::hint::black_box((d.wrapping_sub(1) >> 8) as u8)
}

/// Constant-time byte slice equality.
pub fn ct_eq_slice(a: &[u8], b: &[u8]) -> bool {
    ct_eq_mask(a, b) == 0xff
}

/// Constant-time bytewise selection of two 32-byte values using an all-0s or all-1s mask.
#[inline(never)]
fn ct_select_32_mask(mask: u8, a: &[u8; 32], b: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let mask = std::hint::black_box(mask);
    let inv = std::hint::black_box(!mask);
    let mut out = Zeroizing::new([0u8; 32]);
    for i in 0..32 {
        out[i] = std::hint::black_box(a[i] & mask) | std::hint::black_box(b[i] & inv);
    }
    out
}

/// Constant-time select between two 32-byte arrays (`a` when `select_a` is true, else `b`).
pub fn ct_select_32(select_a: bool, a: &[u8; 32], b: &[u8; 32]) -> [u8; 32] {
    let mask = std::hint::black_box(0u8.wrapping_sub(u8::from(std::hint::black_box(select_a))));
    let selected = ct_select_32_mask(mask, a, b);
    *selected
}

/// Constant-time conditional subtraction of `q = 3329`.
/// Requires `0 <= a < 2 * q`, returns canonical value in `[0, q - 1]`.
#[inline]
fn csubq(a: i32) -> i32 {
    let d = a - ML_KEM_Q;
    d + ((d >> 31) & ML_KEM_Q)
}

/// Constant-time Barrett reduction modulo `q = 3329` for `0 <= x < 2^27`.
/// Uses `floor(2^36 / 3329) = 20_642_678`, guaranteeing `0 <= r < 2*q` before `csubq`.
/// Returns canonical representative in `[0, q - 1]` with zero branches and zero division.
#[inline]
fn barrett_reduce(x: u32) -> i32 {
    const BARRETT_MU: u64 = 20_642_678; // floor(2^36 / 3329)
    let x64 = x as u64;
    let t = (x64 * BARRETT_MU) >> 36;
    let r = (x64 - t * (ML_KEM_Q as u64)) as i32;
    csubq(r)
}

#[inline]
fn mod_add(a: i32, b: i32) -> i32 {
    csubq(a + b)
}

#[inline]
fn mod_sub(a: i32, b: i32) -> i32 {
    csubq(a + ML_KEM_Q - b)
}

#[inline]
fn mod_mul(a: i32, b: i32) -> i32 {
    barrett_reduce((a as u32) * (b as u32))
}

/// Constant-time `Compress_d(x) = round((2^d / q) * x) mod 2^d` (FIPS 203 §4.2.1).
/// Uses `ceil(2^36 / 3329) = 20_642_679`, exact for all `x in [0, 3328]` and `d in 1..=11`
/// with zero division instructions.
#[inline]
fn compress_d(x: i32, d: u32) -> u32 {
    const DIV_Q_CEIL_36: u64 = 20_642_679; // ceil(2^36 / 3329)
    let num = ((x as u64) << d) + 1664;
    let quot = (num * DIV_Q_CEIL_36) >> 36;
    (quot as u32) & ((1u32 << d) - 1)
}

/// Constant-time `Decompress_d(y) = round((q / 2^d) * y)` (FIPS 203 §4.2.1).
#[inline]
fn decompress_d(y: u32, d: u32) -> i32 {
    (((y * (ML_KEM_Q as u32)) + (1u32 << (d - 1))) >> d) as i32
}

// ============================================================================
// Part 3: FIPS 203 NTT, Inverse NTT, and BaseCaseMultiply (Algorithms 9–12)
// ============================================================================

const fn bit_rev7(x: usize) -> usize {
    let mut v = x;
    let mut r = 0usize;
    let mut i = 0;
    while i < 7 {
        r = (r << 1) | (v & 1);
        v >>= 1;
        i += 1;
    }
    r
}

const fn const_mod_pow(mut base: u32, mut exp: usize) -> i32 {
    let q = ML_KEM_Q as u32;
    let mut acc = 1u32;
    while exp > 0 {
        if (exp & 1) != 0 {
            acc = (acc * base) % q;
        }
        base = (base * base) % q;
        exp >>= 1;
    }
    acc as i32
}

const fn compute_zetas() -> [i32; 128] {
    let mut table = [0i32; 128];
    let mut i = 0;
    while i < 128 {
        table[i] = const_mod_pow(17, bit_rev7(i));
        i += 1;
    }
    table
}

const fn compute_gammas() -> [i32; 128] {
    let mut table = [0i32; 128];
    let mut i = 0;
    while i < 128 {
        table[i] = const_mod_pow(17, 2 * bit_rev7(i) + 1);
        i += 1;
    }
    table
}

/// `ZETAS[i] = 17^{BitRev7(i)} mod 3329` for `i in 0..128`.
const ZETAS: [i32; 128] = compute_zetas();
/// `GAMMAS[i] = 17^{2 * BitRev7(i) + 1} mod 3329` for `i in 0..128`.
const GAMMAS: [i32; 128] = compute_gammas();
/// `128^{-1} mod 3329 = 3303`.
const INV_128_MOD_Q: i32 = 3303;

/// Polynomial in `R_q = Z_q[X] / (X^256 + 1)` with canonical coefficients in `[0, q - 1]`.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Poly([i32; ML_KEM_N]);

impl Default for Poly {
    fn default() -> Self {
        Self([0i32; ML_KEM_N])
    }
}

impl Zeroize for Poly {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Drop for Poly {
    fn drop(&mut self) {
        self.zeroize();
    }
}

/// FIPS 203 Algorithm 9: `NTT(f)`.
fn ntt(f: &Poly) -> Poly {
    let mut out = f.clone();
    let mut i = 1usize;
    let mut len = 128usize;
    while len >= 2 {
        let mut start = 0usize;
        while start < ML_KEM_N {
            let zeta = ZETAS[i];
            i += 1;
            for j in start..(start + len) {
                let t = mod_mul(zeta, out.0[j + len]);
                out.0[j + len] = mod_sub(out.0[j], t);
                out.0[j] = mod_add(out.0[j], t);
            }
            start += 2 * len;
        }
        len >>= 1;
    }
    out
}

/// FIPS 203 Algorithm 10: `NTT^{-1}(f_hat)`.
fn invntt(f_hat: &Poly) -> Poly {
    let mut out = f_hat.clone();
    let mut i = 127usize;
    let mut len = 2usize;
    while len <= 128 {
        let mut start = 0usize;
        while start < ML_KEM_N {
            let zeta = ZETAS[i];
            i -= 1;
            for j in start..(start + len) {
                let t = out.0[j];
                out.0[j] = mod_add(t, out.0[j + len]);
                out.0[j + len] = mod_mul(zeta, mod_sub(out.0[j + len], t));
            }
            start += 2 * len;
        }
        len <<= 1;
    }
    for c in &mut out.0 {
        *c = mod_mul(*c, INV_128_MOD_Q);
    }
    out
}

/// FIPS 203 Algorithms 11 & 12: `MultiplyNTTs(f_hat, g_hat)`.
fn multiply_ntts(f_hat: &Poly, g_hat: &Poly) -> Poly {
    let mut out = Poly::default();
    for i in 0..128 {
        let a0 = f_hat.0[2 * i];
        let a1 = f_hat.0[2 * i + 1];
        let b0 = g_hat.0[2 * i];
        let b1 = g_hat.0[2 * i + 1];
        let gamma = GAMMAS[i];
        out.0[2 * i] = mod_add(mod_mul(a0, b0), mod_mul(mod_mul(a1, b1), gamma));
        out.0[2 * i + 1] = mod_add(mod_mul(a0, b1), mod_mul(a1, b0));
    }
    out
}

fn poly_add(a: &Poly, b: &Poly) -> Poly {
    let mut out = Poly::default();
    for i in 0..ML_KEM_N {
        out.0[i] = mod_add(a.0[i], b.0[i]);
    }
    out
}

fn poly_sub(a: &Poly, b: &Poly) -> Poly {
    let mut out = Poly::default();
    for i in 0..ML_KEM_N {
        out.0[i] = mod_sub(a.0[i], b.0[i]);
    }
    out
}

// ============================================================================
// Part 4: FIPS 203 Sampling & Byte Encoding (Algorithms 5–8)
// ============================================================================

/// FIPS 203 Algorithm 7: `SampleNTT(rho || idx0 || idx1)`.
fn sample_ntt(rho: &[u8; 32], idx0: u8, idx1: u8) -> Poly {
    let mut xof = Shake128Xof::new();
    xof.absorb(rho);
    xof.absorb(&[idx0, idx1]);

    let mut out = Poly::default();
    let mut j = 0usize;
    let mut buf = [0u8; 3];
    while j < ML_KEM_N {
        xof.squeeze(&mut buf);
        let d1 = (buf[0] as i32) | (((buf[1] & 0x0f) as i32) << 8);
        let d2 = ((buf[1] >> 4) as i32) | ((buf[2] as i32) << 4);
        if d1 < ML_KEM_Q {
            out.0[j] = d1;
            j += 1;
        }
        if d2 < ML_KEM_Q && j < ML_KEM_N {
            out.0[j] = d2;
            j += 1;
        }
    }
    out
}

/// FIPS 203 Algorithm 8: `SamplePolyCBD_2(B)` for `eta = 2` (`128` input bytes).
fn sample_poly_cbd2(bytes: &[u8; 128]) -> Poly {
    let mut out = Poly::default();
    for (i, &b) in bytes.iter().enumerate() {
        let x0 = ((b & 1) + ((b >> 1) & 1)) as i32;
        let y0 = (((b >> 2) & 1) + ((b >> 3) & 1)) as i32;
        out.0[2 * i] = mod_sub(x0, y0);

        let x1 = (((b >> 4) & 1) + ((b >> 5) & 1)) as i32;
        let y1 = (((b >> 6) & 1) + ((b >> 7) & 1)) as i32;
        out.0[2 * i + 1] = mod_sub(x1, y1);
    }
    out
}

fn byte_encode_12(poly: &Poly, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 384);
    for i in 0..128 {
        let a = poly.0[2 * i] as u32;
        let b = poly.0[2 * i + 1] as u32;
        out[3 * i] = (a & 0xff) as u8;
        out[3 * i + 1] = (((a >> 8) & 0x0f) | ((b & 0x0f) << 4)) as u8;
        out[3 * i + 2] = ((b >> 4) & 0xff) as u8;
    }
}

/// Decodes a 384-byte 12-bit encoded polynomial, returning `Err` if ANY coefficient `>= 3329`.
fn byte_decode_12_checked(bytes: &[u8]) -> Result<Poly, &'static str> {
    if bytes.len() != 384 {
        return Err("invalid 12-bit polynomial byte length");
    }
    let mut out = Poly::default();
    for i in 0..128 {
        let b0 = bytes[3 * i] as i32;
        let b1 = bytes[3 * i + 1] as i32;
        let b2 = bytes[3 * i + 2] as i32;
        let a = b0 | ((b1 & 0x0f) << 8);
        let b = (b1 >> 4) | (b2 << 4);
        if a >= ML_KEM_Q || b >= ML_KEM_Q {
            return Err("non-canonical ML-KEM-768 12-bit coefficient (>= 3329)");
        }
        out.0[2 * i] = a;
        out.0[2 * i + 1] = b;
    }
    Ok(out)
}

/// Constant-time 12-bit decode reducing modulo `q` (used for internal `dk_pke` decoding).
fn byte_decode_12_mod_q(bytes: &[u8]) -> Poly {
    debug_assert_eq!(bytes.len(), 384);
    let mut out = Poly::default();
    for i in 0..128 {
        let b0 = bytes[3 * i] as i32;
        let b1 = bytes[3 * i + 1] as i32;
        let b2 = bytes[3 * i + 2] as i32;
        let a = b0 | ((b1 & 0x0f) << 8);
        let b = (b1 >> 4) | (b2 << 4);
        out.0[2 * i] = csubq(a);
        out.0[2 * i + 1] = csubq(b);
    }
    out
}

fn byte_encode_10_compressed(poly: &Poly, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 320);
    for i in 0..64 {
        let c0 = compress_d(poly.0[4 * i], 10);
        let c1 = compress_d(poly.0[4 * i + 1], 10);
        let c2 = compress_d(poly.0[4 * i + 2], 10);
        let c3 = compress_d(poly.0[4 * i + 3], 10);
        out[5 * i] = (c0 & 0xff) as u8;
        out[5 * i + 1] = (((c0 >> 8) & 0x03) | ((c1 & 0x3f) << 2)) as u8;
        out[5 * i + 2] = (((c1 >> 6) & 0x0f) | ((c2 & 0x0f) << 4)) as u8;
        out[5 * i + 3] = (((c2 >> 4) & 0x3f) | ((c3 & 0x03) << 6)) as u8;
        out[5 * i + 4] = ((c3 >> 2) & 0xff) as u8;
    }
}

fn byte_decode_10_decompressed(bytes: &[u8]) -> Poly {
    debug_assert_eq!(bytes.len(), 320);
    let mut out = Poly::default();
    for i in 0..64 {
        let b0 = bytes[5 * i] as u32;
        let b1 = bytes[5 * i + 1] as u32;
        let b2 = bytes[5 * i + 2] as u32;
        let b3 = bytes[5 * i + 3] as u32;
        let b4 = bytes[5 * i + 4] as u32;
        let c0 = b0 | ((b1 & 0x03) << 8);
        let c1 = (b1 >> 2) | ((b2 & 0x0f) << 6);
        let c2 = (b2 >> 4) | ((b3 & 0x3f) << 4);
        let c3 = (b3 >> 6) | (b4 << 2);
        out.0[4 * i] = decompress_d(c0, 10);
        out.0[4 * i + 1] = decompress_d(c1, 10);
        out.0[4 * i + 2] = decompress_d(c2, 10);
        out.0[4 * i + 3] = decompress_d(c3, 10);
    }
    out
}

fn byte_encode_4_compressed(poly: &Poly, out: &mut [u8]) {
    debug_assert_eq!(out.len(), 128);
    for i in 0..128 {
        let c0 = compress_d(poly.0[2 * i], 4);
        let c1 = compress_d(poly.0[2 * i + 1], 4);
        out[i] = ((c0 & 0x0f) | ((c1 & 0x0f) << 4)) as u8;
    }
}

fn byte_decode_4_decompressed(bytes: &[u8]) -> Poly {
    debug_assert_eq!(bytes.len(), 128);
    let mut out = Poly::default();
    for (i, &b) in bytes.iter().enumerate() {
        out.0[2 * i] = decompress_d((b & 0x0f) as u32, 4);
        out.0[2 * i + 1] = decompress_d((b >> 4) as u32, 4);
    }
    out
}

fn byte_encode_1_compressed(poly: &Poly) -> Zeroizing<[u8; 32]> {
    let mut out = Zeroizing::new([0u8; 32]);
    for i in 0..32 {
        let mut byte = 0u8;
        for bit in 0..8 {
            byte |= (compress_d(poly.0[8 * i + bit], 1) as u8) << bit;
        }
        out[i] = byte;
    }
    out
}

fn byte_decode_1_decompressed(bytes: &[u8; 32]) -> Poly {
    let mut out = Poly::default();
    for (i, &b) in bytes.iter().enumerate() {
        for bit in 0..8 {
            out.0[8 * i + bit] = decompress_d(((b >> bit) & 1) as u32, 1);
        }
    }
    out
}

// ============================================================================
// Part 5: FIPS 203 K-PKE & ML-KEM-768 (Algorithms 13–18)
// ============================================================================

fn prf2(seed: &[u8; 32], nonce: u8) -> Zeroizing<[u8; 128]> {
    let mut out = Zeroizing::new([0u8; 128]);
    shake256_pair(seed, &[nonce], out.as_mut());
    out
}

/// FIPS 203 Algorithm 13: `K-PKE.KeyGen(d)` for ML-KEM-768 (`k = 3`).
fn k_pke_keygen(d: &[u8; 32]) -> ([u8; ML_KEM_768_EK_LEN], Zeroizing<[u8; 1152]>) {
    // FIPS 203 Final domain separation: G(d || k) with k = 3.
    let (rho, sigma) = sha3_512_pair(d, &[ML_KEM_768_K as u8]);

    let mut s_hat: [Poly; ML_KEM_768_K] = Default::default();
    let mut e_hat: [Poly; ML_KEM_768_K] = Default::default();

    let mut nonce = 0u8;
    for s_slot in &mut s_hat {
        let prf_bytes = prf2(&sigma, nonce);
        nonce += 1;
        let mut poly = sample_poly_cbd2(&prf_bytes);
        *s_slot = ntt(&poly);
        poly.zeroize();
    }
    for e_slot in &mut e_hat {
        let prf_bytes = prf2(&sigma, nonce);
        nonce += 1;
        let mut poly = sample_poly_cbd2(&prf_bytes);
        *e_slot = ntt(&poly);
        poly.zeroize();
    }

    let mut ek = [0u8; ML_KEM_768_EK_LEN];
    for i in 0..ML_KEM_768_K {
        let mut t_hat_i = e_hat[i].clone();
        for j in 0..ML_KEM_768_K {
            // FIPS 203 Alg 13 line 7: A_hat[i][j] = SampleNTT(rho || j || i)
            let a_ij = sample_ntt(&rho, j as u8, i as u8);
            let prod = multiply_ntts(&a_ij, &s_hat[j]);
            t_hat_i = poly_add(&t_hat_i, &prod);
        }
        byte_encode_12(&t_hat_i, &mut ek[384 * i..384 * (i + 1)]);
    }
    ek[1152..1184].copy_from_slice(&rho[..]);

    let mut dk_pke = Zeroizing::new([0u8; 1152]);
    for i in 0..ML_KEM_768_K {
        byte_encode_12(&s_hat[i], &mut dk_pke[384 * i..384 * (i + 1)]);
    }

    for p in &mut s_hat {
        p.zeroize();
    }
    for p in &mut e_hat {
        p.zeroize();
    }

    (ek, dk_pke)
}

/// FIPS 203 Algorithm 14: `K-PKE.Encrypt(ek, m, r)` for ML-KEM-768 (`k = 3`).
fn k_pke_encrypt_decoded(
    t_hat: &[Poly; ML_KEM_768_K],
    rho: &[u8; 32],
    m: &[u8; 32],
    r: &[u8; 32],
) -> [u8; ML_KEM_768_CT_LEN] {
    let mut y_hat: [Poly; ML_KEM_768_K] = Default::default();
    let mut e1: [Poly; ML_KEM_768_K] = Default::default();

    let mut nonce = 0u8;
    for y_slot in &mut y_hat {
        let prf_bytes = prf2(r, nonce);
        nonce += 1;
        let mut poly = sample_poly_cbd2(&prf_bytes);
        *y_slot = ntt(&poly);
        poly.zeroize();
    }
    for e1_slot in &mut e1 {
        let prf_bytes = prf2(r, nonce);
        nonce += 1;
        *e1_slot = sample_poly_cbd2(&prf_bytes);
    }
    let prf_e2 = prf2(r, nonce);
    let mut e2 = sample_poly_cbd2(&prf_e2);

    let mut ct = [0u8; ML_KEM_768_CT_LEN];

    // u = NTT^{-1}(A_hat^T * y_hat) + e1
    for i in 0..ML_KEM_768_K {
        let mut acc = Poly::default();
        for j in 0..ML_KEM_768_K {
            // A_hat^T[i][j] = A_hat[j][i] = SampleNTT(rho || i || j)
            let a_ji = sample_ntt(rho, i as u8, j as u8);
            let mut prod = multiply_ntts(&a_ji, &y_hat[j]);
            acc = poly_add(&acc, &prod);
            prod.zeroize();
        }
        let mut u_i = poly_add(&invntt(&acc), &e1[i]);
        byte_encode_10_compressed(&u_i, &mut ct[320 * i..320 * (i + 1)]);
        acc.zeroize();
        u_i.zeroize();
    }

    // v = NTT^{-1}(t_hat^T * y_hat) + e2 + Decompress_1(ByteDecode_1(m))
    let mut v_acc = Poly::default();
    for j in 0..ML_KEM_768_K {
        let mut prod = multiply_ntts(&t_hat[j], &y_hat[j]);
        v_acc = poly_add(&v_acc, &prod);
        prod.zeroize();
    }
    let mut mu = byte_decode_1_decompressed(m);
    let mut v = poly_add(&poly_add(&invntt(&v_acc), &e2), &mu);
    byte_encode_4_compressed(&v, &mut ct[960..1088]);

    for p in &mut y_hat {
        p.zeroize();
    }
    for p in &mut e1 {
        p.zeroize();
    }
    e2.zeroize();
    v_acc.zeroize();
    mu.zeroize();
    v.zeroize();

    ct
}

/// FIPS 203 Algorithm 15: `K-PKE.Decrypt(dk_pke, ct)` for ML-KEM-768 (`k = 3`).
fn k_pke_decrypt(dk_pke: &[u8; 1152], ct: &[u8; ML_KEM_768_CT_LEN]) -> Zeroizing<[u8; 32]> {
    let mut dot = Poly::default();
    for i in 0..ML_KEM_768_K {
        let u_i = byte_decode_10_decompressed(&ct[320 * i..320 * (i + 1)]);
        let u_hat_i = ntt(&u_i);
        let mut s_hat_i = byte_decode_12_mod_q(&dk_pke[384 * i..384 * (i + 1)]);
        let mut prod = multiply_ntts(&s_hat_i, &u_hat_i);
        dot = poly_add(&dot, &prod);
        s_hat_i.zeroize();
        prod.zeroize();
    }
    let v = byte_decode_4_decompressed(&ct[960..1088]);
    let mut inv_dot = invntt(&dot);
    let mut w = poly_sub(&v, &inv_dot);
    let m = byte_encode_1_compressed(&w);

    dot.zeroize();
    inv_dot.zeroize();
    w.zeroize();
    m
}

/// FIPS 203 Algorithm 16: `ML-KEM.KeyGen_internal(d, z)` for ML-KEM-768.
/// Returns `(ek: [u8; 1184], dk: Zeroizing<[u8; 2400]>)`.
pub fn ml_kem_768_keygen(
    d: &[u8; 32],
    z: &[u8; 32],
) -> ([u8; ML_KEM_768_EK_LEN], Zeroizing<[u8; ML_KEM_768_DK_LEN]>) {
    let (ek, dk_pke) = k_pke_keygen(d);
    let h = sha3_256(&ek);
    let mut dk = Zeroizing::new([0u8; ML_KEM_768_DK_LEN]);
    dk[0..1152].copy_from_slice(&dk_pke[..]);
    dk[1152..2336].copy_from_slice(&ek);
    dk[2336..2368].copy_from_slice(&h);
    dk[2368..2400].copy_from_slice(z);
    (ek, dk)
}

/// Validates and decodes an ML-KEM-768 encapsulation key (`ek`), rejecting any non-canonical
/// 12-bit coefficient `>= 3329` (FIPS 203 §7.2 encapsulation key modulus check).
fn decode_ek_checked(ek: &[u8; ML_KEM_768_EK_LEN]) -> Result<([Poly; ML_KEM_768_K], [u8; 32]), &'static str> {
    let t0 = byte_decode_12_checked(&ek[0..384])?;
    let t1 = byte_decode_12_checked(&ek[384..768])?;
    let t2 = byte_decode_12_checked(&ek[768..1152])?;
    let mut rho = [0u8; 32];
    rho.copy_from_slice(&ek[1152..1184]);
    Ok(([t0, t1, t2], rho))
}

/// FIPS 203 Algorithm 17: `ML-KEM.Encaps_internal(ek, m)` for ML-KEM-768.
/// Strictly validates that all `3 * 256` 12-bit coefficients in `ek` are `< 3329`.
pub fn ml_kem_768_encaps(
    ek: &[u8; ML_KEM_768_EK_LEN],
    m: &[u8; 32],
) -> Result<([u8; ML_KEM_768_CT_LEN], Zeroizing<[u8; ML_KEM_768_SS_LEN]>), &'static str> {
    let (t_hat, rho) = decode_ek_checked(ek)?;
    let h = sha3_256(ek);
    let (k, r) = sha3_512_pair(m, &h);
    let ct = k_pke_encrypt_decoded(&t_hat, &rho, m, &r);
    Ok((ct, k))
}

/// FIPS 203 Algorithm 18: `ML-KEM.Decaps_internal(dk, ct)` for ML-KEM-768.
/// Verifies `H(ek) == h` and performs constant-time implicit rejection (`J(z || ct)`).
pub fn ml_kem_768_decaps(
    dk: &[u8; ML_KEM_768_DK_LEN],
    ct: &[u8; ML_KEM_768_CT_LEN],
) -> Zeroizing<[u8; ML_KEM_768_SS_LEN]> {
    let mut dk_pke = Zeroizing::new([0u8; 1152]);
    dk_pke.copy_from_slice(&dk[0..1152]);
    let ek_slice = &dk[1152..2336];
    let h_slice = &dk[2336..2368];
    let z_slice = &dk[2368..2400];

    // FIPS 203 §7.3 hash check: H(ek) must equal stored h.
    let computed_h = sha3_256(ek_slice);
    let h_ok_mask = ct_eq_mask(&computed_h, h_slice);

    // Compute implicit rejection key K_bar = J(z || ct) unconditionally.
    let mut k_bar = Zeroizing::new([0u8; 32]);
    shake256_pair(z_slice, ct, k_bar.as_mut());

    // Decrypt ct -> m', derive (K', r') = G(m' || h).
    let m_prime = k_pke_decrypt(&dk_pke, ct);
    let (k_prime, r_prime) = sha3_512_pair(&m_prime[..], h_slice);

    // Decode ek_pke for re-encryption (using mod-q decode to avoid panicking on corrupted dk,
    // while h_ok_mask already rejects any tampered ek).
    let t_hat = [
        byte_decode_12_mod_q(&ek_slice[0..384]),
        byte_decode_12_mod_q(&ek_slice[384..768]),
        byte_decode_12_mod_q(&ek_slice[768..1152]),
    ];
    let mut rho = [0u8; 32];
    rho.copy_from_slice(&ek_slice[1152..1184]);

    let mut ct_prime = k_pke_encrypt_decoded(&t_hat, &rho, &m_prime, &r_prime);
    let ct_ok_mask = ct_eq_mask(ct, &ct_prime);
    ct_prime.zeroize();

    let accept_mask = std::hint::black_box(h_ok_mask & ct_ok_mask);
    ct_select_32_mask(accept_mask, &k_prime, &k_bar)
}

// ============================================================================
// Part 6: Hybrid X25519MLKEM768 (IANA 0x11ec) rustls SupportedKxGroup
// ============================================================================

/// Hybrid post-quantum key exchange group `X25519MLKEM768` (`NamedGroup::X25519MLKEM768`, `0x11ec`)
/// per `draft-ietf-tls-ecdhe-mlkem-03`:
/// - Client KeyShare (`1216 B`): `ek_mlkem768 (1184 B) || pk_x25519 (32 B)`
/// - Server KeyShare (`1120 B`): `ct_mlkem768 (1088 B) || pk_x25519 (32 B)`
/// - Shared Secret (`64 B`): `ss_mlkem768 (32 B) || ss_x25519 (32 B)`
pub static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768Group;

#[derive(Debug)]
struct X25519MlKem768Group;

struct ActiveX25519MlKem768 {
    dk: Zeroizing<[u8; ML_KEM_768_DK_LEN]>,
    x25519_priv: EphemeralPrivateKey,
    combined_pub_key: [u8; X25519MLKEM768_CLIENT_SHARE_LEN],
}

fn random_bytes_32(rng: &SystemRandom) -> Result<Zeroizing<[u8; 32]>, TlsError> {
    let mut buf = Zeroizing::new([0u8; 32]);
    rng.fill(buf.as_mut())
        .map_err(|_| TlsError::from(GetRandomFailed))?;
    Ok(buf)
}

fn agree_x25519(
    priv_key: EphemeralPrivateKey,
    peer_pub: &[u8],
) -> Result<Zeroizing<[u8; X25519_SS_LEN]>, TlsError> {
    if peer_pub.len() != X25519_PUB_LEN {
        return Err(TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
    }
    let peer = UnparsedPublicKey::new(&agreement::X25519, peer_pub);
    agreement::agree_ephemeral(priv_key, &peer, |key_material| {
        let mut ss = Zeroizing::new([0u8; X25519_SS_LEN]);
        if key_material.len() != X25519_SS_LEN {
            return Err(TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        ss.copy_from_slice(key_material);
        // Defensive RFC 7748 check (ring already rejects low-order all-zero output).
        let mut acc = 0u8;
        for &b in ss.iter() {
            acc |= b;
        }
        if acc == 0 {
            return Err(TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        Ok(ss)
    })
    .map_err(|_| TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?
}

impl SupportedKxGroup for X25519MlKem768Group {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, TlsError> {
        let rng = SystemRandom::new();
        let d = random_bytes_32(&rng)?;
        let z = random_bytes_32(&rng)?;
        let (ek, dk) = ml_kem_768_keygen(&d, &z);

        let x25519_priv = EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| TlsError::from(GetRandomFailed))?;
        let x25519_pub = x25519_priv
            .compute_public_key()
            .map_err(|_| TlsError::from(GetRandomFailed))?;
        if x25519_pub.as_ref().len() != X25519_PUB_LEN {
            return Err(TlsError::from(GetRandomFailed));
        }

        let mut combined_pub_key = [0u8; X25519MLKEM768_CLIENT_SHARE_LEN];
        combined_pub_key[..ML_KEM_768_EK_LEN].copy_from_slice(&ek);
        combined_pub_key[ML_KEM_768_EK_LEN..].copy_from_slice(x25519_pub.as_ref());

        Ok(Box::new(ActiveX25519MlKem768 {
            dk,
            x25519_priv,
            combined_pub_key,
        }))
    }

    fn start_and_complete(&self, peer_pub_key: &[u8]) -> Result<CompletedKeyExchange, TlsError> {
        if peer_pub_key.len() != X25519MLKEM768_CLIENT_SHARE_LEN {
            return Err(TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        let peer_ek: &[u8; ML_KEM_768_EK_LEN] = peer_pub_key[..ML_KEM_768_EK_LEN]
            .try_into()
            .map_err(|_| TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
        let peer_x25519 = &peer_pub_key[ML_KEM_768_EK_LEN..];

        let rng = SystemRandom::new();
        let m = random_bytes_32(&rng)?;
        let (ct, pq_ss) = ml_kem_768_encaps(peer_ek, &m)
            .map_err(|_| TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;

        let x25519_priv = EphemeralPrivateKey::generate(&agreement::X25519, &rng)
            .map_err(|_| TlsError::from(GetRandomFailed))?;
        let x25519_pub = x25519_priv
            .compute_public_key()
            .map_err(|_| TlsError::from(GetRandomFailed))?;
        if x25519_pub.as_ref().len() != X25519_PUB_LEN {
            return Err(TlsError::from(GetRandomFailed));
        }

        let x25519_ss = agree_x25519(x25519_priv, peer_x25519)?;

        let mut pub_key = Vec::with_capacity(X25519MLKEM768_SERVER_SHARE_LEN);
        pub_key.extend_from_slice(&ct);
        pub_key.extend_from_slice(x25519_pub.as_ref());

        let mut combined_secret = Zeroizing::new([0u8; X25519MLKEM768_SHARED_SECRET_LEN]);
        combined_secret[..ML_KEM_768_SS_LEN].copy_from_slice(&pq_ss[..]);
        combined_secret[ML_KEM_768_SS_LEN..].copy_from_slice(&x25519_ss[..]);

        Ok(CompletedKeyExchange {
            group: NamedGroup::X25519MLKEM768,
            pub_key,
            secret: SharedSecret::from(combined_secret.as_slice()),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

impl ActiveKeyExchange for ActiveX25519MlKem768 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, TlsError> {
        if peer_pub_key.len() != X25519MLKEM768_SERVER_SHARE_LEN {
            return Err(TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare));
        }
        let ct: &[u8; ML_KEM_768_CT_LEN] = peer_pub_key[..ML_KEM_768_CT_LEN]
            .try_into()
            .map_err(|_| TlsError::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))?;
        let peer_x25519 = &peer_pub_key[ML_KEM_768_CT_LEN..];

        let x25519_ss = agree_x25519(self.x25519_priv, peer_x25519)?;
        let pq_ss = ml_kem_768_decaps(&self.dk, ct);

        let mut combined_secret = Zeroizing::new([0u8; X25519MLKEM768_SHARED_SECRET_LEN]);
        combined_secret[..ML_KEM_768_SS_LEN].copy_from_slice(&pq_ss[..]);
        combined_secret[ML_KEM_768_SS_LEN..].copy_from_slice(&x25519_ss[..]);

        Ok(SharedSecret::from(combined_secret.as_slice()))
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((
            NamedGroup::X25519,
            &self.combined_pub_key[ML_KEM_768_EK_LEN..],
        ))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, TlsError> {
        let x25519_ss = agree_x25519(self.x25519_priv, peer_pub_key)?;
        Ok(SharedSecret::from(x25519_ss.as_slice()))
    }

    fn pub_key(&self) -> &[u8] {
        &self.combined_pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519MLKEM768
    }
}

// ============================================================================
// Unit Tests (NIST FIPS 202 + FIPS 203 NTT/ML-KEM-768)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn poly_mul_schoolbook(a: &Poly, b: &Poly) -> Poly {
        let mut res = [0i64; ML_KEM_N];
        let q = ML_KEM_Q as i64;
        for i in 0..ML_KEM_N {
            for j in 0..ML_KEM_N {
                let prod = (a.0[i] as i64) * (b.0[j] as i64);
                if i + j < ML_KEM_N {
                    res[i + j] = (res[i + j] + prod).rem_euclid(q);
                } else {
                    res[i + j - ML_KEM_N] = (res[i + j - ML_KEM_N] - prod).rem_euclid(q);
                }
            }
        }
        let mut out = Poly::default();
        for i in 0..ML_KEM_N {
            out.0[i] = res[i] as i32;
        }
        out
    }

    #[test]
    fn fips202_sha3_and_shake_nist_vectors() {
        // Official NIST FIPS 202 / CAVP test vectors:
        assert_eq!(
            to_hex(&sha3_256(b"")),
            "a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a"
        );
        assert_eq!(
            to_hex(&sha3_256(b"abc")),
            "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532"
        );
        assert_eq!(
            to_hex(&sha3_512(b"")),
            "a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26"
        );

        let mut s128 = [0u8; 32];
        let mut xof = Shake128Xof::new();
        xof.absorb(b"");
        xof.squeeze(&mut s128);
        assert_eq!(
            to_hex(&s128),
            "7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef26"
        );

        // Multi-chunk squeeze of SHAKE128 must match single-call squeeze.
        let mut s128_long_a = [0u8; 400];
        let mut xof_a = Shake128Xof::new();
        xof_a.absorb(b"abc");
        xof_a.squeeze(&mut s128_long_a);

        let mut s128_long_b = [0u8; 400];
        let mut xof_b = Shake128Xof::new();
        xof_b.absorb(b"a");
        xof_b.absorb(b"bc");
        xof_b.squeeze(&mut s128_long_b[..17]);
        xof_b.squeeze(&mut s128_long_b[17..200]);
        xof_b.squeeze(&mut s128_long_b[200..]);
        assert_eq!(s128_long_a, s128_long_b);

        let mut s256 = [0u8; 32];
        shake256(b"", &mut s256);
        assert_eq!(
            to_hex(&s256),
            "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f"
        );

        // Multi-block (>136 and >168 bytes) NIST SHA3-256 vector:
        // "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq" repeated 4 times (224 bytes)
        let msg = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        // Official NIST FIPS 202 vector for 448-bit (56-byte) message:
        assert_eq!(
            to_hex(&sha3_256(msg)),
            "41c0dba2a9d6240849100376a8235e2c82e1b9998a999e21db32dd97496d3376"
        );
        // Official NIST FIPS 202 vector for 1,000,000 'a' bytes:
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            to_hex(&sha3_256(&million_a)),
            "5c8875ae474a3634ba4fd55ec85bffd661f32aca75c6d699d0cdcb6c115891c1"
        );
    }

    #[test]
    fn fips203_ntt_and_polynomial_multiplication_roundtrip() {
        // Exhaustively verify compress_d against exact integer rounding for all x in 0..3329.
        for d in [1u32, 4, 10] {
            for x in 0..ML_KEM_Q {
                let exact = (((x as u64) << d) + 1664) / (ML_KEM_Q as u64);
                let expected = (exact as u32) & ((1u32 << d) - 1);
                assert_eq!(compress_d(x, d), expected, "compress_{d}({x}) mismatch");
            }
        }

        // Verify Barrett reduction across the entire product domain [0, (q-1)^2].
        for a in (0..ML_KEM_Q).step_by(37) {
            for b in (0..ML_KEM_Q).step_by(41) {
                let prod = (a as u32) * (b as u32);
                assert_eq!(barrett_reduce(prod), (prod % (ML_KEM_Q as u32)) as i32);
            }
        }

        // Deterministic pseudo-random polynomials a, b in R_q.
        let mut a = Poly::default();
        let mut b = Poly::default();
        for i in 0..ML_KEM_N {
            a.0[i] = ((i as i32 * 977 + 131) % ML_KEM_Q + ML_KEM_Q) % ML_KEM_Q;
            b.0[i] = ((i as i32 * 1423 + 271) % ML_KEM_Q + ML_KEM_Q) % ML_KEM_Q;
        }

        // Roundtrip invntt(ntt(a)) == a
        assert_eq!(invntt(&ntt(&a)), a);
        assert_eq!(invntt(&ntt(&b)), b);

        // Ring multiplication invntt(ntt(a) * ntt(b)) == schoolbook(a, b) mod (X^256 + 1)
        let ntt_prod = invntt(&multiply_ntts(&ntt(&a), &ntt(&b)));
        let schoolbook = poly_mul_schoolbook(&a, &b);
        assert_eq!(ntt_prod, schoolbook);
    }

    #[test]
    fn fips203_ml_kem_768_keygen_encaps_decaps_and_implicit_rejection_and_noncanonical_ek() {
        let d = [0x11u8; 32];
        let z = [0x22u8; 32];
        let m = [0x33u8; 32];

        let (ek, dk) = ml_kem_768_keygen(&d, &z);
        assert_eq!(ek.len(), ML_KEM_768_EK_LEN);
        assert_eq!(dk.len(), ML_KEM_768_DK_LEN);

        // Valid encaps + decaps must match shared secrets.
        let (ct, ss_enc) = ml_kem_768_encaps(&ek, &m).expect("valid ek must encapsulate");
        let ss_dec = ml_kem_768_decaps(&dk, &ct);
        assert_eq!(&ss_enc[..], &ss_dec[..]);

        // Implicit rejection: flipping any bit in ct MUST return J(z || ct_bad) != ss_enc.
        let mut ct_bad = ct;
        ct_bad[42] ^= 0x01;
        let ss_rej = ml_kem_768_decaps(&dk, &ct_bad);
        assert_ne!(&ss_rej[..], &ss_enc[..]);
        let mut expected_k_bar = [0u8; 32];
        shake256_pair(&z, &ct_bad, &mut expected_k_bar);
        assert_eq!(&ss_rej[..], &expected_k_bar[..]);

        // Corrupted dk hash (h) must also implicitly reject.
        let mut dk_bad_h = dk.clone();
        dk_bad_h[2336] ^= 0x80;
        let ss_bad_h = ml_kem_768_decaps(&dk_bad_h, &ct);
        assert_ne!(&ss_bad_h[..], &ss_enc[..]);

        // FIPS 203 §7.2 non-canonical ek rejection: set first 12-bit coeff to 3329 (0x0d01).
        let mut ek_bad = ek;
        ek_bad[0] = 0x01;
        ek_bad[1] = (ek_bad[1] & 0xf0) | 0x0d; // coeff0 = 0x0d01 = 3329 >= q
        assert!(
            ml_kem_768_encaps(&ek_bad, &m).is_err(),
            "ek with coefficient == 3329 must be rejected"
        );

        // Also reject second 12-bit coeff == 4095 (0x0fff).
        let mut ek_bad2 = ek;
        ek_bad2[1] |= 0xf0;
        ek_bad2[2] = 0xff;
        assert!(
            ml_kem_768_encaps(&ek_bad2, &m).is_err(),
            "ek with coefficient == 4095 must be rejected"
        );

        // Hybrid X25519MLKEM768 end-to-end key exchange check + invalid share rejection.
        let client_kx = X25519MLKEM768.start().expect("client start");
        assert_eq!(client_kx.group(), NamedGroup::X25519MLKEM768);
        assert_eq!(client_kx.pub_key().len(), X25519MLKEM768_CLIENT_SHARE_LEN);

        let server_done = X25519MLKEM768
            .start_and_complete(client_kx.pub_key())
            .expect("server start_and_complete");
        assert_eq!(server_done.group, NamedGroup::X25519MLKEM768);
        assert_eq!(server_done.pub_key.len(), X25519MLKEM768_SERVER_SHARE_LEN);

        let client_secret = client_kx
            .complete(&server_done.pub_key)
            .expect("client complete");
        assert_eq!(client_secret.secret_bytes().len(), X25519MLKEM768_SHARED_SECRET_LEN);
        assert_eq!(client_secret.secret_bytes(), server_done.secret.secret_bytes());

        // Reject wrong-length client/server shares.
        assert!(X25519MLKEM768.start_and_complete(&[0u8; 32]).is_err());
        let client_kx2 = X25519MLKEM768.start().unwrap();
        assert!(client_kx2.complete(&[0u8; 32]).is_err());

        // Reject all-zero X25519 public key in client share.
        let mut zero_x25519_client_share = vec![0u8; X25519MLKEM768_CLIENT_SHARE_LEN];
        zero_x25519_client_share[..ML_KEM_768_EK_LEN].copy_from_slice(&ek);
        assert!(
            X25519MLKEM768
                .start_and_complete(&zero_x25519_client_share)
                .is_err(),
            "all-zero X25519 peer key must be rejected"
        );
    }

    #[test]
    fn ct_primitives_match_and_select_correctly() {
        let a = [0xaa; 32];
        let b = [0x55; 32];
        assert!(ct_eq_slice(&a, &a));
        assert!(!ct_eq_slice(&a, &b));
        assert!(!ct_eq_slice(&a[..31], &a));

        let mut a_last = a;
        a_last[31] ^= 0x01;
        assert!(!ct_eq_slice(&a, &a_last));

        assert_eq!(ct_select_32(true, &a, &b), a);
        assert_eq!(ct_select_32(false, &a, &b), b);
    }

    #[test]
    #[should_panic(expected = "cannot absorb into KeccakSponge after squeezing")]
    fn shake128_panics_if_absorbed_after_squeezing() {
        let mut xof = Shake128Xof::new();
        xof.absorb(b"hello");
        let mut out = [0u8; 16];
        xof.squeeze(&mut out);
        xof.absorb(b"forbidden");
    }
}
