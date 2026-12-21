//! Self-contained, zero-CVE NaCl `crypto_box` (`X25519` + `HSalsa20` + `XSalsa20` + `Poly1305`).
//!
//! Required for Tailscale DERP v2 `ClientInfo`/`ServerInfo` framing and Disco `"TS💬"` packets.
//! Avoids the unmaintained `xsalsa20poly1305` (`RUSTSEC-2023-0037`) crate while matching NaCl
//! and RFC 8439 test vectors byte-for-byte.

use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

const SIGMA: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[inline]
fn quarter_round(x: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    x[b] ^= x[a].wrapping_add(x[d]).rotate_left(7);
    x[c] ^= x[b].wrapping_add(x[a]).rotate_left(9);
    x[d] ^= x[c].wrapping_add(x[b]).rotate_left(13);
    x[a] ^= x[d].wrapping_add(x[c]).rotate_left(18);
}

fn salsa20_core_rounds(state: &mut [u32; 16]) {
    for _ in 0..10 {
        // Column rounds
        quarter_round(state, 0, 4, 8, 12);
        quarter_round(state, 5, 9, 13, 1);
        quarter_round(state, 10, 14, 2, 6);
        quarter_round(state, 15, 3, 7, 11);
        // Row rounds
        quarter_round(state, 0, 1, 2, 3);
        quarter_round(state, 5, 6, 7, 4);
        quarter_round(state, 10, 11, 8, 9);
        quarter_round(state, 15, 12, 13, 14);
    }
}

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn hsalsa20(key: &[u8; 32], input: &[u8; 16]) -> [u8; 32] {
    let mut x = [
        SIGMA[0],
        read_u32_le(&key[0..4]),
        read_u32_le(&key[4..8]),
        read_u32_le(&key[8..12]),
        read_u32_le(&key[12..16]),
        SIGMA[1],
        read_u32_le(&input[0..4]),
        read_u32_le(&input[4..8]),
        read_u32_le(&input[8..12]),
        read_u32_le(&input[12..16]),
        SIGMA[2],
        read_u32_le(&key[16..20]),
        read_u32_le(&key[20..24]),
        read_u32_le(&key[24..28]),
        read_u32_le(&key[28..32]),
        SIGMA[3],
    ];
    salsa20_core_rounds(&mut x);
    let words = [x[0], x[5], x[10], x[15], x[6], x[7], x[8], x[9]];
    let mut out = [0u8; 32];
    for (i, w) in words.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    x.zeroize();
    out
}

fn salsa20_block(key: &[u8; 32], nonce8: &[u8; 8], counter: u64) -> [u8; 64] {
    let mut init = [
        SIGMA[0],
        read_u32_le(&key[0..4]),
        read_u32_le(&key[4..8]),
        read_u32_le(&key[8..12]),
        read_u32_le(&key[12..16]),
        SIGMA[1],
        read_u32_le(&nonce8[0..4]),
        read_u32_le(&nonce8[4..8]),
        (counter & 0xffff_ffff) as u32,
        (counter >> 32) as u32,
        SIGMA[2],
        read_u32_le(&key[16..20]),
        read_u32_le(&key[20..24]),
        read_u32_le(&key[24..28]),
        read_u32_le(&key[28..32]),
        SIGMA[3],
    ];
    let mut x = init;
    salsa20_core_rounds(&mut x);
    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = x[i].wrapping_add(init[i]);
        out[i * 4..(i + 1) * 4].copy_from_slice(&w.to_le_bytes());
    }
    x.zeroize();
    init.zeroize();
    out
}

fn xsalsa20_keystream_xor(key: &[u8; 32], nonce: &[u8; 24], data: &mut [u8]) -> [u8; 32] {
    let mut n16 = [0u8; 16];
    n16.copy_from_slice(&nonce[..16]);
    let mut subkey = hsalsa20(key, &n16);
    let mut n8 = [0u8; 8];
    n8.copy_from_slice(&nonce[16..24]);

    // Block 0: first 32 bytes are Poly1305 one-time key; next 32 bytes XOR first 32 bytes of msg
    let mut block0 = salsa20_block(&subkey, &n8, 0);
    let mut poly_key = [0u8; 32];
    poly_key.copy_from_slice(&block0[..32]);

    let first_chunk = data.len().min(32);
    for i in 0..first_chunk {
        data[i] ^= block0[32 + i];
    }
    block0.zeroize();

    let mut offset = first_chunk;
    let mut counter = 1u64;
    while offset < data.len() {
        let mut blk = salsa20_block(&subkey, &n8, counter);
        let take = (data.len() - offset).min(64);
        for i in 0..take {
            data[offset + i] ^= blk[i];
        }
        blk.zeroize();
        offset += take;
        counter += 1;
    }

    subkey.zeroize();
    poly_key
}

/// Constant-time Poly1305 MAC (RFC 8439 §2.5, radix-2^26 5-limb arithmetic).
pub fn poly1305_mac(key: &[u8; 32], msg: &[u8]) -> [u8; 16] {
    let mut r0 = (u32::from_le_bytes([key[0], key[1], key[2], key[3]])) & 0x03ff_ffff;
    let mut r1 = (u32::from_le_bytes([key[3], key[4], key[5], key[6]]) >> 2) & 0x03ff_ff03;
    let mut r2 = (u32::from_le_bytes([key[6], key[7], key[8], key[9]]) >> 4) & 0x03ff_c0ff;
    let mut r3 = (u32::from_le_bytes([key[9], key[10], key[11], key[12]]) >> 6) & 0x03f0_3fff;
    let mut r4 = (u32::from_le_bytes([key[12], key[13], key[14], key[15]]) >> 8) & 0x000f_ffff;

    let s1 = r1 * 5;
    let s2 = r2 * 5;
    let s3 = r3 * 5;
    let s4 = r4 * 5;

    let mut h0: u32 = 0;
    let mut h1: u32 = 0;
    let mut h2: u32 = 0;
    let mut h3: u32 = 0;
    let mut h4: u32 = 0;

    for chunk in msg.chunks(16) {
        let mut block = [0u8; 17];
        block[..chunk.len()].copy_from_slice(chunk);
        block[chunk.len()] = 1;

        let t0 = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        let t1 = u32::from_le_bytes([block[3], block[4], block[5], block[6]]) >> 2;
        let t2 = u32::from_le_bytes([block[6], block[7], block[8], block[9]]) >> 4;
        let t3 = u32::from_le_bytes([block[9], block[10], block[11], block[12]]) >> 6;
        let t4 = (u32::from_le_bytes([block[12], block[13], block[14], block[15]]) >> 8)
            | ((block[16] as u32) << 24);

        h0 += t0 & 0x03ff_ffff;
        h1 += t1 & 0x03ff_ffff;
        h2 += t2 & 0x03ff_ffff;
        h3 += t3 & 0x03ff_ffff;
        h4 += t4;

        let d0 = (h0 as u64) * (r0 as u64)
            + (h1 as u64) * (s4 as u64)
            + (h2 as u64) * (s3 as u64)
            + (h3 as u64) * (s2 as u64)
            + (h4 as u64) * (s1 as u64);
        let mut d1 = (h0 as u64) * (r1 as u64)
            + (h1 as u64) * (r0 as u64)
            + (h2 as u64) * (s4 as u64)
            + (h3 as u64) * (s3 as u64)
            + (h4 as u64) * (s2 as u64);
        let mut d2 = (h0 as u64) * (r2 as u64)
            + (h1 as u64) * (r1 as u64)
            + (h2 as u64) * (r0 as u64)
            + (h3 as u64) * (s4 as u64)
            + (h4 as u64) * (s3 as u64);
        let mut d3 = (h0 as u64) * (r3 as u64)
            + (h1 as u64) * (r2 as u64)
            + (h2 as u64) * (r1 as u64)
            + (h3 as u64) * (r0 as u64)
            + (h4 as u64) * (s4 as u64);
        let mut d4 = (h0 as u64) * (r4 as u64)
            + (h1 as u64) * (r3 as u64)
            + (h2 as u64) * (r2 as u64)
            + (h3 as u64) * (r1 as u64)
            + (h4 as u64) * (r0 as u64);

        let mut c = (d0 >> 26) as u32;
        h0 = (d0 as u32) & 0x03ff_ffff;
        d1 += c as u64;
        c = (d1 >> 26) as u32;
        h1 = (d1 as u32) & 0x03ff_ffff;
        d2 += c as u64;
        c = (d2 >> 26) as u32;
        h2 = (d2 as u32) & 0x03ff_ffff;
        d3 += c as u64;
        c = (d3 >> 26) as u32;
        h3 = (d3 as u32) & 0x03ff_ffff;
        d4 += c as u64;
        c = (d4 >> 26) as u32;
        h4 = (d4 as u32) & 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;
    }

    // Final carry propagation
    let mut c = h1 >> 26;
    h1 &= 0x03ff_ffff;
    h2 += c;
    c = h2 >> 26;
    h2 &= 0x03ff_ffff;
    h3 += c;
    c = h3 >> 26;
    h3 &= 0x03ff_ffff;
    h4 += c;
    c = h4 >> 26;
    h4 &= 0x03ff_ffff;
    h0 += c * 5;
    c = h0 >> 26;
    h0 &= 0x03ff_ffff;
    h1 += c;

    // Compute h - p = h + 5 - 2^130
    let mut g0 = h0.wrapping_add(5);
    c = g0 >> 26;
    g0 &= 0x03ff_ffff;
    let mut g1 = h1.wrapping_add(c);
    c = g1 >> 26;
    g1 &= 0x03ff_ffff;
    let mut g2 = h2.wrapping_add(c);
    c = g2 >> 26;
    g2 &= 0x03ff_ffff;
    let mut g3 = h3.wrapping_add(c);
    c = g3 >> 26;
    g3 &= 0x03ff_ffff;
    let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

    // Select h if h < p, else g (constant-time)
    let mut mask = (g4 >> 31).wrapping_sub(1);
    g0 &= mask;
    g1 &= mask;
    g2 &= mask;
    g3 &= mask;
    let g4_m = g4 & mask;
    mask = !mask;
    h0 = (h0 & mask) | g0;
    h1 = (h1 & mask) | g1;
    h2 = (h2 & mask) | g2;
    h3 = (h3 & mask) | g3;
    h4 = (h4 & mask) | g4_m;

    // Convert back to 4 x u32 and add s (key[16..32])
    let f0 = (h0 | (h1 << 26)) as u64 + u32::from_le_bytes([key[16], key[17], key[18], key[19]]) as u64;
    let f1 = ((h1 >> 6) | (h2 << 20)) as u64
        + u32::from_le_bytes([key[20], key[21], key[22], key[23]]) as u64
        + (f0 >> 32);
    let f2 = ((h2 >> 12) | (h3 << 14)) as u64
        + u32::from_le_bytes([key[24], key[25], key[26], key[27]]) as u64
        + (f1 >> 32);
    let f3 = ((h3 >> 18) | (h4 << 8)) as u64
        + u32::from_le_bytes([key[28], key[29], key[30], key[31]]) as u64
        + (f2 >> 32);

    r0.zeroize();
    r1.zeroize();
    r2.zeroize();
    r3.zeroize();
    r4.zeroize();

    let mut tag = [0u8; 16];
    tag[0..4].copy_from_slice(&(f0 as u32).to_le_bytes());
    tag[4..8].copy_from_slice(&(f1 as u32).to_le_bytes());
    tag[8..12].copy_from_slice(&(f2 as u32).to_le_bytes());
    tag[12..16].copy_from_slice(&(f3 as u32).to_le_bytes());
    tag
}

/// Computes the NaCl `crypto_box_beforenm` shared symmetric key: `HSalsa20(X25519(priv, pub), 0)`.
/// Rejects low-order Curve25519 points that produce an all-zero shared secret.
pub fn box_beforenm(my_priv: &[u8; 32], peer_pub: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, String> {
    let secret = StaticSecret::from(*my_priv);
    let peer = PublicKey::from(*peer_pub);
    let shared = Zeroizing::new(secret.diffie_hellman(&peer).to_bytes());
    if shared.iter().all(|&b| b == 0) {
        return Err("NaCl X25519 rejected low-order peer public key (all-zero shared secret)".to_string());
    }
    Ok(Zeroizing::new(hsalsa20(&shared, &[0u8; 16])))
}

/// Encrypts `plaintext` with NaCl `crypto_box_afternm` (returns `16-byte tag || ciphertext`).
pub fn box_seal_afternm(shared_key: &[u8; 32], nonce: &[u8; 24], plaintext: &[u8]) -> Vec<u8> {
    let mut ct = plaintext.to_vec();
    let mut poly_key = xsalsa20_keystream_xor(shared_key, nonce, &mut ct);
    let tag = poly1305_mac(&poly_key, &ct);
    poly_key.zeroize();
    let mut out = Vec::with_capacity(16 + ct.len());
    out.extend_from_slice(&tag);
    out.extend_from_slice(&ct);
    out
}

/// Decrypts NaCl `crypto_box_open_afternm` (`16-byte tag || ciphertext`) with constant-time MAC check.
pub fn box_open_afternm(
    shared_key: &[u8; 32],
    nonce: &[u8; 24],
    sealed: &[u8],
) -> Result<Vec<u8>, String> {
    if sealed.len() < 16 {
        return Err("NaCl box ciphertext shorter than 16-byte Poly1305 tag".to_string());
    }
    let tag = &sealed[..16];
    let ct = &sealed[16..];

    // Derive Poly1305 one-time key WITHOUT decrypting before MAC verification!
    let mut n16 = [0u8; 16];
    n16.copy_from_slice(&nonce[..16]);
    let mut subkey = hsalsa20(shared_key, &n16);
    let mut n8 = [0u8; 8];
    n8.copy_from_slice(&nonce[16..24]);
    let mut block0 = salsa20_block(&subkey, &n8, 0);
    let mut poly_key = [0u8; 32];
    poly_key.copy_from_slice(&block0[..32]);
    block0.zeroize();
    subkey.zeroize();

    let expected_tag = poly1305_mac(&poly_key, ct);
    poly_key.zeroize();
    if !lattice_core::constant_time_eq(tag, &expected_tag) {
        return Err("NaCl box authentication failed (Poly1305 MAC mismatch)".to_string());
    }

    let mut pt = ct.to_vec();
    let mut pk2 = xsalsa20_keystream_xor(shared_key, nonce, &mut pt);
    pk2.zeroize();
    Ok(pt)
}

pub fn try_box_seal(
    my_priv: &[u8; 32],
    peer_pub: &[u8; 32],
    nonce: &[u8; 24],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let shared = box_beforenm(my_priv, peer_pub)?;
    Ok(box_seal_afternm(&shared, nonce, plaintext))
}

pub fn box_seal(
    my_priv: &[u8; 32],
    peer_pub: &[u8; 32],
    nonce: &[u8; 24],
    plaintext: &[u8],
) -> Vec<u8> {
    try_box_seal(my_priv, peer_pub, nonce, plaintext).unwrap_or_default()
}

pub fn box_open(
    my_priv: &[u8; 32],
    peer_pub: &[u8; 32],
    nonce: &[u8; 24],
    sealed: &[u8],
) -> Result<Vec<u8>, String> {
    let shared = box_beforenm(my_priv, peer_pub)?;
    box_open_afternm(&shared, nonce, sealed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_bytes(s: &str) -> Vec<u8> {
        let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..clean.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn poly1305_matches_rfc8439_section_2_5_2_test_vector() {
        let key: [u8; 32] = hex_to_bytes(
            "85d6be7857556d337f4452fe42d506a80103808afb0db2fd4abff6af4149f51b",
        )
        .try_into()
        .unwrap();
        let msg = b"Cryptographic Forum Research Group";
        let tag = poly1305_mac(&key, msg);
        let expected = hex_to_bytes("a8061dc1305136c6c22b8baf0c0127a9");
        assert_eq!(&tag[..], &expected[..]);
    }

    #[test]
    fn nacl_crypto_box_matches_official_nacl_test_vector() {
        // Official NaCl / TweetNaCl / libsodium crypto_box test vector!
        let alice_sk: [u8; 32] = hex_to_bytes(
            "77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a",
        )
        .try_into()
        .unwrap();
        let bob_pk: [u8; 32] = hex_to_bytes(
            "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f",
        )
        .try_into()
        .unwrap();
        let bob_sk: [u8; 32] = hex_to_bytes(
            "5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb",
        )
        .try_into()
        .unwrap();
        let alice_pk: [u8; 32] = hex_to_bytes(
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a",
        )
        .try_into()
        .unwrap();
        let nonce: [u8; 24] = hex_to_bytes("69696ee955b62b73cd62bda875fc73d68219e0036b7a0b37")
            .try_into()
            .unwrap();
        let msg = hex_to_bytes(
            "be075fc53c81f2d5cf141316ebeb0c7b5228c52a4c62cbd44b66849b64244ffce5ecbaaf33bd751a1ac728d45e6c61296cdc3c01233561f41db66cce314adb310e3be8250c46f06dceea3a7fa1348057e2f6556ad6b1318a024a838f21af1fde048977eb48f59ffd4924ca1c60902e52f0a089bc76897040e082f937763848645e0705",
        );
        let expected_box = hex_to_bytes(
            "f3ffc7703f9400e52a7dfb4b3d3305d98e993b9f48681273c29650ba32fc76ce48332ea7164d96a4476fb8c531a1186ac0dfc17c98dce87b4da7f011ec48c97271d2c20f9b928fe2270d6fb863d51738b48eeee314a7cc8ab932164548e526ae90224368517acfeabd6bb3732bc0e9da99832b61ca01b6de56244a9e88d5f9b37973f622a43d14a6599b1f654cb45a74e355a5",
        );

        let sealed = box_seal(&alice_sk, &bob_pk, &nonce, &msg);
        assert_eq!(sealed, expected_box, "NaCl crypto_box output must match official test vector");

        let opened = box_open(&bob_sk, &alice_pk, &nonce, &sealed).expect("Bob opens Alice box");
        assert_eq!(opened, msg);

        // Tampering with ciphertext MUST fail authentication
        let mut tampered = sealed.clone();
        tampered[20] ^= 0x01;
        assert!(box_open(&bob_sk, &alice_pk, &nonce, &tampered).is_err());

        // Low-order all-zero public key MUST be rejected
        assert!(box_beforenm(&alice_sk, &[0u8; 32]).is_err());
        assert!(box_open(&bob_sk, &[0u8; 32], &nonce, &sealed).is_err());
    }
}
