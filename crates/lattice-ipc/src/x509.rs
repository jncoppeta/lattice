//! Zero-CVE Pure-Rust RFC 5280 X.509 v3 Certificate Generator & Inspector (backed by `ring`).
//!
//! Produces DER-encoded X.509 v3 certificates (ECDSA P-256 / Ed25519) accepted by
//! `rustls 0.23` (`ring`), `rustls-webpki`, and Node.js TLS 1.3.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{
    ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA256_ASN1_SIGNING, ED25519, EcdsaKeyPair, Ed25519KeyPair,
    KeyPair, UnparsedPublicKey,
};
use rustls::RootCertStore;
use rustls::server::WebPkiClientVerifier;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyAlg {
    #[default]
    P256,
    Ed25519,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CertRole {
    Ca,
    Server,
    Client,
    Peer,
}

pub struct GeneratedCert {
    pub cert_pem: String,
    pub key_pem: Zeroizing<String>,
    pub fingerprint_sha256: String,
    pub not_after_rfc3339: String,
    pub subject_cn: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CertMeta {
    pub fingerprint_sha256: String,
    pub subject_cn: String,
    pub not_after_rfc3339: String,
    pub days_until_expiry: i64,
    pub is_ca: bool,
    pub expired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PkiInitResult {
    pub tls_dir: PathBuf,
    pub ca_fingerprint_sha256: String,
    pub daemon_fingerprint_sha256: String,
    pub ui_fingerprint_sha256: String,
    pub cli_fingerprint_sha256: String,
    pub files: Vec<String>,
}

// ============================================================================
// Standard X.509 / PKIX OIDs
// ============================================================================
const OID_EC_PUBLIC_KEY: &[u32] = &[1, 2, 840, 10045, 2, 1];
const OID_PRIME256V1: &[u32] = &[1, 2, 840, 10045, 3, 1, 7];
const OID_ECDSA_WITH_SHA256: &[u32] = &[1, 2, 840, 10045, 4, 3, 2];
const OID_ED25519: &[u32] = &[1, 3, 101, 112];

const OID_COMMON_NAME: &[u32] = &[2, 5, 4, 3];
const OID_ORGANIZATION: &[u32] = &[2, 5, 4, 10];

const OID_EXT_SKI: &[u32] = &[2, 5, 29, 14];
const OID_EXT_KEY_USAGE: &[u32] = &[2, 5, 29, 15];
const OID_EXT_SAN: &[u32] = &[2, 5, 29, 17];
const OID_EXT_BASIC_CONSTRAINTS: &[u32] = &[2, 5, 29, 19];
const OID_EXT_AKI: &[u32] = &[2, 5, 29, 35];
const OID_EXT_EKU: &[u32] = &[2, 5, 29, 37];

const OID_EKU_SERVER_AUTH: &[u32] = &[1, 3, 6, 1, 5, 5, 7, 3, 1];
const OID_EKU_CLIENT_AUTH: &[u32] = &[1, 3, 6, 1, 5, 5, 7, 3, 2];

// ============================================================================
// ASN.1 DER Encoder (minimal RFC 5280 subset)
// ============================================================================
fn der_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= 0xFF_FFFF {
        out.push(0x83);
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 6);
    out.push(tag);
    der_len(content.len(), &mut out);
    out.extend_from_slice(content);
    out
}

fn der_seq(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut content = Vec::with_capacity(total);
    for p in parts {
        content.extend_from_slice(p);
    }
    der_tlv(0x30, &content)
}

fn der_set(parts: &[&[u8]]) -> Vec<u8> {
    let total: usize = parts.iter().map(|p| p.len()).sum();
    let mut content = Vec::with_capacity(total);
    for p in parts {
        content.extend_from_slice(p);
    }
    der_tlv(0x31, &content)
}

fn der_integer_positive(bytes: &[u8]) -> Vec<u8> {
    let mut trimmed = bytes;
    while trimmed.len() > 1 && trimmed[0] == 0x00 {
        trimmed = &trimmed[1..];
    }
    if trimmed.is_empty() {
        return der_tlv(0x02, &[0x00]);
    }
    if (trimmed[0] & 0x80) != 0 {
        let mut padded = Vec::with_capacity(trimmed.len() + 1);
        padded.push(0x00);
        padded.extend_from_slice(trimmed);
        der_tlv(0x02, &padded)
    } else {
        der_tlv(0x02, trimmed)
    }
}

fn der_integer_u8(val: u8) -> Vec<u8> {
    der_integer_positive(&[val])
}

fn der_bool_true() -> Vec<u8> {
    vec![0x01, 0x01, 0xFF]
}

fn der_bit_string(unused_bits: u8, data: &[u8]) -> Vec<u8> {
    let mut content = Vec::with_capacity(data.len() + 1);
    content.push(unused_bits);
    content.extend_from_slice(data);
    der_tlv(0x03, &content)
}

fn der_octet_string(data: &[u8]) -> Vec<u8> {
    der_tlv(0x04, data)
}

fn der_utf8_string(s: &str) -> Vec<u8> {
    der_tlv(0x0C, s.as_bytes())
}

fn der_explicit(ctx_num: u8, inner: &[u8]) -> Vec<u8> {
    der_tlv(0xA0 | (ctx_num & 0x1F), inner)
}

fn der_implicit_primitive(ctx_num: u8, data: &[u8]) -> Vec<u8> {
    der_tlv(0x80 | (ctx_num & 0x1F), data)
}

fn encode_oid_arc(mut val: u32, out: &mut Vec<u8>) {
    if val < 128 {
        out.push(val as u8);
        return;
    }
    let mut tmp = [0u8; 5];
    let mut idx = 0usize;
    tmp[idx] = (val & 0x7F) as u8;
    idx += 1;
    val >>= 7;
    while val > 0 {
        tmp[idx] = ((val & 0x7F) as u8) | 0x80;
        idx += 1;
        val >>= 7;
    }
    while idx > 0 {
        idx -= 1;
        out.push(tmp[idx]);
    }
}

fn der_oid(arcs: &[u32]) -> Vec<u8> {
    assert!(arcs.len() >= 2, "OID requires at least 2 arcs");
    let mut content = Vec::with_capacity(arcs.len() * 2);
    encode_oid_arc(arcs[0] * 40 + arcs[1], &mut content);
    for &arc in &arcs[2..] {
        encode_oid_arc(arc, &mut content);
    }
    der_tlv(0x06, &content)
}

// ============================================================================
// UTC Civil Calendar & X.509 Time Encoding / Decoding
// ============================================================================
fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32)
}

fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 {
        month as u64 - 3
    } else {
        month as u64 + 9
    };
    let doy = (153 * mp + 2) / 5 + day as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn unix_secs_to_parts(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, tod / 3600, (tod % 3600) / 60, tod % 60)
}

fn parts_to_unix_secs(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Result<i64, String> {
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || min > 59
        || sec > 60
    {
        return Err("invalid date/time in certificate".to_string());
    }
    let days = days_from_civil(year, month, day);
    let (ry, rm, rd) = civil_from_days(days);
    if ry != year || rm != month || rd != day {
        return Err("invalid calendar date in certificate".to_string());
    }
    Ok(days * 86_400 + hour as i64 * 3600 + min as i64 * 60 + sec as i64)
}

fn unix_secs_to_rfc3339(secs: i64) -> String {
    let (y, m, d, h, min, s) = unix_secs_to_parts(secs);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{min:02}:{s:02}Z")
}

/// RFC 5280 §4.1.2.5: UTCTime (0x17) for 1950..=2049, GeneralizedTime (0x18) for >= 2050.
fn der_x509_time(unix_secs: i64) -> Vec<u8> {
    let (y, m, d, h, min, s) = unix_secs_to_parts(unix_secs);
    if (1950..=2049).contains(&y) {
        let yy = y % 100;
        let text = format!("{yy:02}{m:02}{d:02}{h:02}{min:02}{s:02}Z");
        der_tlv(0x17, text.as_bytes())
    } else {
        let text = format!("{y:04}{m:02}{d:02}{h:02}{min:02}{s:02}Z");
        der_tlv(0x18, text.as_bytes())
    }
}

fn parse_x509_time(tag: u8, val: &[u8]) -> Result<i64, String> {
    let s = std::str::from_utf8(val).map_err(|_| "non-UTF8 time in certificate")?;
    if !s.ends_with('Z') {
        return Err(format!("certificate time missing trailing Z: {s}"));
    }
    let digits = &s[..s.len() - 1];
    match tag {
        0x17 => {
            if digits.len() != 12 {
                return Err(format!("invalid UTCTime length: {s}"));
            }
            let yy: i32 = digits[0..2].parse().map_err(|_| "bad UTCTime year")?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            let month: u32 = digits[2..4].parse().map_err(|_| "bad UTCTime month")?;
            let day: u32 = digits[4..6].parse().map_err(|_| "bad UTCTime day")?;
            let hour: u32 = digits[6..8].parse().map_err(|_| "bad UTCTime hour")?;
            let min: u32 = digits[8..10].parse().map_err(|_| "bad UTCTime min")?;
            let sec: u32 = digits[10..12].parse().map_err(|_| "bad UTCTime sec")?;
            parts_to_unix_secs(year, month, day, hour, min, sec)
        }
        0x18 => {
            if digits.len() != 14 {
                return Err(format!("invalid GeneralizedTime length: {s}"));
            }
            let year: i32 = digits[0..4].parse().map_err(|_| "bad GeneralizedTime year")?;
            let month: u32 = digits[4..6]
                .parse()
                .map_err(|_| "bad GeneralizedTime month")?;
            let day: u32 = digits[6..8].parse().map_err(|_| "bad GeneralizedTime day")?;
            let hour: u32 = digits[8..10]
                .parse()
                .map_err(|_| "bad GeneralizedTime hour")?;
            let min: u32 = digits[10..12]
                .parse()
                .map_err(|_| "bad GeneralizedTime min")?;
            let sec: u32 = digits[12..14]
                .parse()
                .map_err(|_| "bad GeneralizedTime sec")?;
            parts_to_unix_secs(year, month, day, hour, min, sec)
        }
        _ => Err(format!("unexpected X.509 time tag 0x{tag:02x}")),
    }
}

// ============================================================================
// PEM / Base64 Codec (zero external dependencies)
// ============================================================================
const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_base64(input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut val: u32 = 0;
    let mut bits: i32 = -8;
    for &b in input {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let d = match b {
            b'A'..=b'Z' => (b - b'A') as u32,
            b'a'..=b'z' => (b - b'a' + 26) as u32,
            b'0'..=b'9' => (b - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(format!("invalid base64 character: 0x{b:02x}")),
        };
        val = (val << 6) | d;
        bits += 6;
        if bits >= 0 {
            out.push(((val >> bits) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Ok(out)
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = encode_base64(der);
    let mut out = String::with_capacity(b64.len() + label.len() * 2 + 64);
    out.push_str("-----BEGIN ");
    out.push_str(label);
    out.push_str("-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("ascii base64"));
        out.push('\n');
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

fn decode_pem_block(pem: &str, expected_label: &str) -> Result<Vec<u8>, String> {
    let begin_marker = format!("-----BEGIN {expected_label}-----");
    let end_marker = format!("-----END {expected_label}-----");
    let start = pem
        .find(&begin_marker)
        .ok_or_else(|| format!("missing PEM header '{begin_marker}'"))?;
    let after_begin = &pem[start + begin_marker.len()..];
    let end = after_begin
        .find(&end_marker)
        .ok_or_else(|| format!("missing PEM footer '{end_marker}'"))?;
    decode_base64(after_begin[..end].as_bytes())
}

fn decode_all_pem_blocks(pem: &str, expected_label: &str) -> Result<Vec<Vec<u8>>, String> {
    let begin_marker = format!("-----BEGIN {expected_label}-----");
    let end_marker = format!("-----END {expected_label}-----");
    let mut blocks = Vec::new();
    let mut rest = pem;
    while let Some(start) = rest.find(&begin_marker) {
        let after_begin = &rest[start + begin_marker.len()..];
        let end = after_begin
            .find(&end_marker)
            .ok_or_else(|| format!("missing PEM footer '{end_marker}'"))?;
        blocks.push(decode_base64(after_begin[..end].as_bytes())?);
        rest = &after_begin[end + end_marker.len()..];
    }
    if blocks.is_empty() {
        return Err(format!("missing PEM header '{begin_marker}'"));
    }
    Ok(blocks)
}

// ============================================================================
// ASN.1 DER Reader & X.509 Certificate Inspector
// ============================================================================
fn read_tlv<'a>(buf: &'a [u8], pos: &mut usize) -> Result<(u8, &'a [u8], &'a [u8]), String> {
    let start = *pos;
    if start >= buf.len() {
        return Err("unexpected EOF in DER".to_string());
    }
    let tag = buf[start];
    *pos += 1;
    if *pos >= buf.len() {
        return Err("truncated DER length".to_string());
    }
    let first_len = buf[*pos];
    *pos += 1;
    let len: usize = if (first_len & 0x80) == 0 {
        first_len as usize
    } else {
        let num_bytes = (first_len & 0x7F) as usize;
        if num_bytes == 0 || num_bytes > 4 {
            return Err("invalid or indefinite DER length".to_string());
        }
        if *pos + num_bytes > buf.len() {
            return Err("truncated long DER length".to_string());
        }
        let mut l: usize = 0;
        for i in 0..num_bytes {
            l = (l << 8) | (buf[*pos + i] as usize);
        }
        *pos += num_bytes;
        l
    };
    if *pos + len > buf.len() {
        return Err("DER value exceeds buffer length".to_string());
    }
    let val = &buf[*pos..*pos + len];
    *pos += len;
    let full = &buf[start..*pos];
    Ok((tag, val, full))
}

fn decode_oid(bytes: &[u8]) -> Result<Vec<u32>, String> {
    if bytes.is_empty() {
        return Err("empty OID".to_string());
    }
    let mut arcs = Vec::with_capacity(8);
    let mut pos = 0usize;
    let first = decode_oid_subid(bytes, &mut pos)?;
    if first < 40 {
        arcs.push(0);
        arcs.push(first);
    } else if first < 80 {
        arcs.push(1);
        arcs.push(first - 40);
    } else {
        arcs.push(2);
        arcs.push(first - 80);
    }
    while pos < bytes.len() {
        arcs.push(decode_oid_subid(bytes, &mut pos)?);
    }
    Ok(arcs)
}

fn decode_oid_subid(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut val: u32 = 0;
    let mut count = 0usize;
    loop {
        if *pos >= bytes.len() {
            return Err("truncated OID subidentifier".to_string());
        }
        let b = bytes[*pos];
        *pos += 1;
        count += 1;
        if count > 5 {
            return Err("OID subidentifier overflow".to_string());
        }
        val = (val << 7) | ((b & 0x7F) as u32);
        if (b & 0x80) == 0 {
            return Ok(val);
        }
    }
}

struct ParsedCert<'a> {
    tbs_raw: &'a [u8],
    sig_alg_oid: Vec<u32>,
    sig_bytes: &'a [u8],
    subject_raw: &'a [u8],
    subject_cn: String,
    not_before_secs: i64,
    not_after_secs: i64,
    spki_pub_bytes: &'a [u8],
    is_ca: bool,
    ski: Option<Vec<u8>>,
}

fn parse_alg_oid(alg_seq_val: &[u8]) -> Result<Vec<u32>, String> {
    let mut p = 0;
    let (tag, oid_val, _) = read_tlv(alg_seq_val, &mut p)?;
    if tag != 0x06 {
        return Err("expected OID inside AlgorithmIdentifier".to_string());
    }
    decode_oid(oid_val)
}

fn parse_subject_cn(name_val: &[u8]) -> Result<String, String> {
    let mut pos = 0;
    let mut cn = String::new();
    while pos < name_val.len() {
        let (set_tag, set_val, _) = read_tlv(name_val, &mut pos)?;
        if set_tag != 0x31 {
            return Err("expected SET in X.509 Name".to_string());
        }
        let mut sp = 0;
        while sp < set_val.len() {
            let (atv_tag, atv_val, _) = read_tlv(set_val, &mut sp)?;
            if atv_tag != 0x30 {
                return Err("expected SEQUENCE in RDN".to_string());
            }
            let mut ap = 0;
            let (oid_tag, oid_bytes, _) = read_tlv(atv_val, &mut ap)?;
            if oid_tag != 0x06 {
                continue;
            }
            let oid = decode_oid(oid_bytes)?;
            let (_val_tag, val_bytes, _) = read_tlv(atv_val, &mut ap)?;
            if oid == OID_COMMON_NAME {
                cn = String::from_utf8_lossy(val_bytes).into_owned();
            }
        }
    }
    Ok(cn)
}

fn parse_cert_der(der: &[u8]) -> Result<ParsedCert<'_>, String> {
    let mut top_pos = 0;
    let (cert_tag, cert_val, _) = read_tlv(der, &mut top_pos)?;
    if cert_tag != 0x30 {
        return Err("certificate must be DER SEQUENCE".to_string());
    }
    let mut cpos = 0;
    let (tbs_tag, tbs_val, tbs_raw) = read_tlv(cert_val, &mut cpos)?;
    if tbs_tag != 0x30 {
        return Err("tbsCertificate must be DER SEQUENCE".to_string());
    }
    let (sig_alg_tag, sig_alg_val, _) = read_tlv(cert_val, &mut cpos)?;
    if sig_alg_tag != 0x30 {
        return Err("signatureAlgorithm must be DER SEQUENCE".to_string());
    }
    let sig_alg_oid = parse_alg_oid(sig_alg_val)?;

    let (sig_val_tag, sig_val_bits, _) = read_tlv(cert_val, &mut cpos)?;
    if sig_val_tag != 0x03 || sig_val_bits.is_empty() || sig_val_bits[0] != 0 {
        return Err("signatureValue must be DER BIT STRING with 0 unused bits".to_string());
    }
    let sig_bytes = &sig_val_bits[1..];

    // Parse TBSCertificate fields
    let mut tpos = 0;
    // Optional [0] EXPLICIT version
    if tpos < tbs_val.len() && tbs_val[tpos] == 0xA0 {
        let _ = read_tlv(tbs_val, &mut tpos)?;
    }
    // serialNumber
    let (ser_tag, _, _) = read_tlv(tbs_val, &mut tpos)?;
    if ser_tag != 0x02 {
        return Err("expected serialNumber INTEGER".to_string());
    }
    // signature AlgorithmIdentifier
    let (inner_sig_tag, _, _) = read_tlv(tbs_val, &mut tpos)?;
    if inner_sig_tag != 0x30 {
        return Err("expected TBS signature AlgorithmIdentifier".to_string());
    }
    // issuer Name
    let (iss_tag, _, _) = read_tlv(tbs_val, &mut tpos)?;
    if iss_tag != 0x30 {
        return Err("expected issuer Name".to_string());
    }
    // validity SEQUENCE { notBefore, notAfter }
    let (val_tag, val_seq, _) = read_tlv(tbs_val, &mut tpos)?;
    if val_tag != 0x30 {
        return Err("expected validity SEQUENCE".to_string());
    }
    let mut vpos = 0;
    let (nb_tag, nb_val, _) = read_tlv(val_seq, &mut vpos)?;
    let not_before_secs = parse_x509_time(nb_tag, nb_val)?;
    let (na_tag, na_val, _) = read_tlv(val_seq, &mut vpos)?;
    let not_after_secs = parse_x509_time(na_tag, na_val)?;

    // subject Name
    let (subj_tag, subj_val, subject_raw) = read_tlv(tbs_val, &mut tpos)?;
    if subj_tag != 0x30 {
        return Err("expected subject Name".to_string());
    }
    let subject_cn = parse_subject_cn(subj_val)?;

    // subjectPublicKeyInfo SEQUENCE { algorithm, subjectPublicKey }
    let (spki_tag, spki_val, _) = read_tlv(tbs_val, &mut tpos)?;
    if spki_tag != 0x30 {
        return Err("expected SubjectPublicKeyInfo SEQUENCE".to_string());
    }
    let mut spos = 0;
    let (spki_alg_tag, spki_alg_val, _) = read_tlv(spki_val, &mut spos)?;
    if spki_alg_tag != 0x30 {
        return Err("expected SPKI algorithm SEQUENCE".to_string());
    }
    let _spki_alg_oid = parse_alg_oid(spki_alg_val)?;
    let (spki_pk_tag, spki_pk_bits, _) = read_tlv(spki_val, &mut spos)?;
    if spki_pk_tag != 0x03 || spki_pk_bits.is_empty() || spki_pk_bits[0] != 0 {
        return Err("expected SPKI subjectPublicKey BIT STRING".to_string());
    }
    let spki_pub_bytes = &spki_pk_bits[1..];

    // Optional issuerUniqueID [1], subjectUniqueID [2], extensions [3]
    let mut is_ca = false;
    let mut ski: Option<Vec<u8>> = None;
    while tpos < tbs_val.len() {
        let (tag, val, _) = read_tlv(tbs_val, &mut tpos)?;
        if tag == 0xA3 {
            let mut ep = 0;
            let (exts_tag, exts_val, _) = read_tlv(val, &mut ep)?;
            if exts_tag != 0x30 {
                return Err("expected Extensions SEQUENCE".to_string());
            }
            let mut xp = 0;
            while xp < exts_val.len() {
                let (ext_tag, ext_val, _) = read_tlv(exts_val, &mut xp)?;
                if ext_tag != 0x30 {
                    continue;
                }
                let mut fpos = 0;
                let (oid_tag, oid_bytes, _) = read_tlv(ext_val, &mut fpos)?;
                if oid_tag != 0x06 {
                    continue;
                }
                let oid = decode_oid(oid_bytes)?;
                let (next_tag, next_val, _) = read_tlv(ext_val, &mut fpos)?;
                let extn_value = if next_tag == 0x01 {
                    // critical BOOLEAN present; next field is extnValue OCTET STRING
                    let (oct_tag, oct_val, _) = read_tlv(ext_val, &mut fpos)?;
                    if oct_tag != 0x04 {
                        continue;
                    }
                    oct_val
                } else if next_tag == 0x04 {
                    next_val
                } else {
                    continue;
                };

                if oid == OID_EXT_BASIC_CONSTRAINTS {
                    let mut bp = 0;
                    if let Ok((bc_tag, bc_val, _)) = read_tlv(extn_value, &mut bp)
                        && bc_tag == 0x30
                        && !bc_val.is_empty()
                    {
                        let mut ip = 0;
                        if let Ok((btag, bval, _)) = read_tlv(bc_val, &mut ip)
                            && btag == 0x01
                            && !bval.is_empty()
                            && bval[0] != 0
                        {
                            is_ca = true;
                        }
                    }
                } else if oid == OID_EXT_SKI {
                    let mut kp = 0;
                    if let Ok((stag, sval, _)) = read_tlv(extn_value, &mut kp)
                        && stag == 0x04
                    {
                        ski = Some(sval.to_vec());
                    }
                }
            }
        }
    }

    Ok(ParsedCert {
        tbs_raw,
        sig_alg_oid,
        sig_bytes,
        subject_raw,
        subject_cn,
        not_before_secs,
        not_after_secs,
        spki_pub_bytes,
        is_ca,
        ski,
    })
}

// ============================================================================
// Keypair Generation, Signing, and X.509 Certificate Builder
// ============================================================================
enum SigningKey {
    P256(EcdsaKeyPair),
    Ed25519(Ed25519KeyPair),
}

impl SigningKey {
    fn generate(alg: KeyAlg, rng: &SystemRandom) -> Result<(Self, Zeroizing<Vec<u8>>), String> {
        match alg {
            KeyAlg::P256 => {
                let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, rng)
                    .map_err(|_| "failed to generate P-256 keypair".to_string())?;
                let pkcs8 = Zeroizing::new(doc.as_ref().to_vec());
                let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8, rng)
                    .map_err(|_| "failed to parse generated P-256 keypair".to_string())?;
                Ok((Self::P256(kp), pkcs8))
            }
            KeyAlg::Ed25519 => {
                let doc = Ed25519KeyPair::generate_pkcs8(rng)
                    .map_err(|_| "failed to generate Ed25519 keypair".to_string())?;
                let pkcs8 = Zeroizing::new(doc.as_ref().to_vec());
                let kp = Ed25519KeyPair::from_pkcs8(&pkcs8)
                    .map_err(|_| "failed to parse generated Ed25519 keypair".to_string())?;
                Ok((Self::Ed25519(kp), pkcs8))
            }
        }
    }

    fn from_pkcs8_der(der: &[u8], rng: &SystemRandom) -> Result<Self, String> {
        if let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, der, rng) {
            return Ok(Self::P256(kp));
        }
        if let Ok(kp) = Ed25519KeyPair::from_pkcs8(der) {
            return Ok(Self::Ed25519(kp));
        }
        if let Ok(kp) = Ed25519KeyPair::from_pkcs8_maybe_unchecked(der) {
            return Ok(Self::Ed25519(kp));
        }
        Err("unsupported or invalid PKCS#8 private key (expected P-256 or Ed25519)".to_string())
    }

    fn public_key_bytes(&self) -> &[u8] {
        match self {
            Self::P256(kp) => kp.public_key().as_ref(),
            Self::Ed25519(kp) => kp.public_key().as_ref(),
        }
    }

    fn spki_der(&self) -> Vec<u8> {
        match self {
            Self::P256(kp) => {
                let alg = der_seq(&[&der_oid(OID_EC_PUBLIC_KEY), &der_oid(OID_PRIME256V1)]);
                let pk = der_bit_string(0, kp.public_key().as_ref());
                der_seq(&[&alg, &pk])
            }
            Self::Ed25519(kp) => {
                let alg = der_seq(&[&der_oid(OID_ED25519)]);
                let pk = der_bit_string(0, kp.public_key().as_ref());
                der_seq(&[&alg, &pk])
            }
        }
    }

    fn sig_alg_der(&self) -> Vec<u8> {
        match self {
            Self::P256(_) => der_seq(&[&der_oid(OID_ECDSA_WITH_SHA256)]),
            Self::Ed25519(_) => der_seq(&[&der_oid(OID_ED25519)]),
        }
    }

    fn sign(&self, rng: &SystemRandom, msg: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            Self::P256(kp) => kp
                .sign(rng, msg)
                .map(|s| s.as_ref().to_vec())
                .map_err(|_| "P-256 signing failed".to_string()),
            Self::Ed25519(kp) => Ok(kp.sign(msg).as_ref().to_vec()),
        }
    }
}

fn compute_ski(pub_key_bytes: &[u8]) -> [u8; 20] {
    let digest = lattice_core::sha256::sha256(pub_key_bytes);
    let mut ski = [0u8; 20];
    ski.copy_from_slice(&digest[..20]);
    ski
}

fn encode_dn(cn: &str) -> Vec<u8> {
    let rdn_o = der_set(&[&der_seq(&[
        &der_oid(OID_ORGANIZATION),
        &der_utf8_string("Lattice"),
    ])]);
    let rdn_cn = der_set(&[&der_seq(&[&der_oid(OID_COMMON_NAME), &der_utf8_string(cn)])]);
    der_seq(&[&rdn_o, &rdn_cn])
}

fn encode_extension(oid: &[u32], critical: bool, value_der: &[u8]) -> Vec<u8> {
    let oid_der = der_oid(oid);
    let val_oct = der_octet_string(value_der);
    if critical {
        let crit = der_bool_true();
        der_seq(&[&oid_der, &crit, &val_oct])
    } else {
        der_seq(&[&oid_der, &val_oct])
    }
}

fn build_extensions(
    role: CertRole,
    subject_ski: &[u8; 20],
    authority_ski: &[u8; 20],
    san_dns: &[String],
    san_ips: &[IpAddr],
) -> Vec<u8> {
    let mut exts: Vec<Vec<u8>> = Vec::new();

    // 1. BasicConstraints (critical)
    let bc_val = match role {
        CertRole::Ca => der_seq(&[&der_bool_true(), &der_integer_u8(0)]),
        CertRole::Server | CertRole::Client | CertRole::Peer => der_seq(&[]),
    };
    exts.push(encode_extension(OID_EXT_BASIC_CONSTRAINTS, true, &bc_val));

    // 2. KeyUsage (critical)
    // CA: keyCertSign (bit 5 = 0x04) | cRLSign (bit 6 = 0x02) = 0x06, 1 unused trailing bit
    // Leaf: digitalSignature (bit 0 = 0x80), 7 unused trailing bits
    let ku_val = match role {
        CertRole::Ca => der_bit_string(1, &[0x06]),
        CertRole::Server | CertRole::Client | CertRole::Peer => der_bit_string(7, &[0x80]),
    };
    exts.push(encode_extension(OID_EXT_KEY_USAGE, true, &ku_val));

    // 3. ExtendedKeyUsage (leaf roles only)
    match role {
        CertRole::Ca => {}
        CertRole::Server => {
            let eku = der_seq(&[&der_oid(OID_EKU_SERVER_AUTH)]);
            exts.push(encode_extension(OID_EXT_EKU, false, &eku));
        }
        CertRole::Client => {
            let eku = der_seq(&[&der_oid(OID_EKU_CLIENT_AUTH)]);
            exts.push(encode_extension(OID_EXT_EKU, false, &eku));
        }
        CertRole::Peer => {
            let eku = der_seq(&[&der_oid(OID_EKU_SERVER_AUTH), &der_oid(OID_EKU_CLIENT_AUTH)]);
            exts.push(encode_extension(OID_EXT_EKU, false, &eku));
        }
    }

    // 4. SubjectKeyIdentifier
    let ski_val = der_octet_string(subject_ski);
    exts.push(encode_extension(OID_EXT_SKI, false, &ski_val));

    // 5. AuthorityKeyIdentifier (keyIdentifier [0] IMPLICIT OCTET STRING)
    let aki_val = der_seq(&[&der_implicit_primitive(0, authority_ski)]);
    exts.push(encode_extension(OID_EXT_AKI, false, &aki_val));

    // 6. SubjectAlternativeName (for Server & Peer; always includes localhost, 127.0.0.1, ::1)
    if matches!(role, CertRole::Server | CertRole::Peer) {
        let mut dns_list: Vec<String> = vec!["localhost".to_string()];
        for d in san_dns {
            let trimmed = d.trim();
            if !trimmed.is_empty() && !dns_list.iter().any(|x| x.eq_ignore_ascii_case(trimmed)) {
                dns_list.push(trimmed.to_string());
            }
        }
        let mut ip_list: Vec<IpAddr> = vec![
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ];
        for &ip in san_ips {
            if !ip_list.contains(&ip) {
                ip_list.push(ip);
            }
        }
        let mut general_names: Vec<Vec<u8>> = Vec::with_capacity(dns_list.len() + ip_list.len());
        for d in &dns_list {
            general_names.push(der_implicit_primitive(2, d.as_bytes()));
        }
        for ip in &ip_list {
            match ip {
                IpAddr::V4(v4) => general_names.push(der_implicit_primitive(7, &v4.octets())),
                IpAddr::V6(v6) => general_names.push(der_implicit_primitive(7, &v6.octets())),
            }
        }
        let refs: Vec<&[u8]> = general_names.iter().map(|v| v.as_slice()).collect();
        let san_val = der_seq(&refs);
        exts.push(encode_extension(OID_EXT_SAN, false, &san_val));
    }

    let ext_refs: Vec<&[u8]> = exts.iter().map(|v| v.as_slice()).collect();
    der_explicit(3, &der_seq(&ext_refs))
}

fn generate_serial_der(rng: &SystemRandom) -> Result<Vec<u8>, String> {
    let mut serial = [0u8; 16];
    rng.fill(&mut serial)
        .map_err(|_| "CSPRNG failed generating certificate serial".to_string())?;
    // Clear sign bit and set LSB of first byte so serial is always strictly positive & minimal 16 bytes
    serial[0] = (serial[0] & 0x7F) | 0x01;
    Ok(der_integer_positive(&serial))
}

#[allow(clippy::too_many_arguments)]
fn build_signed_cert_with_window(
    subject_key: &SigningKey,
    subject_pkcs8: Zeroizing<Vec<u8>>,
    issuer_key: &SigningKey,
    issuer_name_der: &[u8],
    authority_ski: &[u8; 20],
    cn: &str,
    role: CertRole,
    san_dns: &[String],
    san_ips: &[IpAddr],
    not_before: i64,
    not_after: i64,
    rng: &SystemRandom,
) -> Result<GeneratedCert, String> {
    if cn.trim().is_empty() {
        return Err("certificate CN must not be empty".to_string());
    }
    if not_after <= not_before {
        return Err("certificate notAfter must be greater than notBefore".to_string());
    }

    let version_der = der_explicit(0, &der_integer_u8(2)); // v3
    let serial_der = generate_serial_der(rng)?;
    let sig_alg_der = issuer_key.sig_alg_der();
    let validity_der = der_seq(&[&der_x509_time(not_before), &der_x509_time(not_after)]);
    let subject_name_der = encode_dn(cn);
    let spki_der = subject_key.spki_der();
    let subject_ski = compute_ski(subject_key.public_key_bytes());
    let extensions_der = build_extensions(role, &subject_ski, authority_ski, san_dns, san_ips);

    let tbs_der = der_seq(&[
        &version_der,
        &serial_der,
        &sig_alg_der,
        issuer_name_der,
        &validity_der,
        &subject_name_der,
        &spki_der,
        &extensions_der,
    ]);

    let sig_bytes = issuer_key.sign(rng, &tbs_der)?;
    let sig_bit_string = der_bit_string(0, &sig_bytes);
    let cert_der = der_seq(&[&tbs_der, &sig_alg_der, &sig_bit_string]);

    let fingerprint_sha256 = lattice_core::sha256_hex(&cert_der);
    let cert_pem = encode_pem("CERTIFICATE", &cert_der);
    let key_pem = Zeroizing::new(encode_pem("PRIVATE KEY", &subject_pkcs8));
    let not_after_rfc3339 = unix_secs_to_rfc3339(not_after);

    Ok(GeneratedCert {
        cert_pem,
        key_pem,
        fingerprint_sha256,
        not_after_rfc3339,
        subject_cn: cn.to_string(),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_signed_cert(
    subject_key: &SigningKey,
    subject_pkcs8: Zeroizing<Vec<u8>>,
    issuer_key: &SigningKey,
    issuer_name_der: &[u8],
    authority_ski: &[u8; 20],
    cn: &str,
    role: CertRole,
    san_dns: &[String],
    san_ips: &[IpAddr],
    days: u32,
    rng: &SystemRandom,
) -> Result<GeneratedCert, String> {
    if days == 0 {
        return Err("certificate validity days must be >= 1".to_string());
    }
    let now = now_unix_secs();
    let not_before = now - 300; // 5 minutes clock skew tolerance
    let not_after = now + (days as i64) * 86_400;
    build_signed_cert_with_window(
        subject_key,
        subject_pkcs8,
        issuer_key,
        issuer_name_der,
        authority_ski,
        cn,
        role,
        san_dns,
        san_ips,
        not_before,
        not_after,
        rng,
    )
}

// ============================================================================
// Public PKI API
// ============================================================================

/// Generates a self-signed Lattice Root CA certificate (X.509 v3, `CA:TRUE, pathLen:0`).
pub fn generate_ca(cn: &str, days: u32, alg: KeyAlg) -> Result<GeneratedCert, String> {
    let rng = SystemRandom::new();
    let (key, pkcs8) = SigningKey::generate(alg, &rng)?;
    let ski = compute_ski(key.public_key_bytes());
    let issuer_der = encode_dn(cn);
    build_signed_cert(
        &key,
        pkcs8,
        &key,
        &issuer_der,
        &ski,
        cn,
        CertRole::Ca,
        &[],
        &[],
        days,
        &rng,
    )
}

/// Issues a leaf certificate (`Server`, `Client`, or `Peer`) signed by the given CA.
#[allow(clippy::too_many_arguments)]
pub fn issue_leaf(
    ca_cert_pem: &str,
    ca_key_pem: &str,
    cn: &str,
    role: CertRole,
    san_dns: &[String],
    san_ips: &[IpAddr],
    days: u32,
    alg: KeyAlg,
) -> Result<GeneratedCert, String> {
    if role == CertRole::Ca {
        return Err("issue_leaf does not issue CA certificates; use generate_ca".to_string());
    }
    let rng = SystemRandom::new();
    let ca_der = decode_pem_block(ca_cert_pem, "CERTIFICATE")?;
    let ca_parsed = parse_cert_der(&ca_der)?;
    if !ca_parsed.is_ca {
        return Err("issuer certificate does not have BasicConstraints CA:TRUE".to_string());
    }

    let ca_key_der = Zeroizing::new(decode_pem_block(ca_key_pem, "PRIVATE KEY")?);
    let ca_key = SigningKey::from_pkcs8_der(&ca_key_der, &rng)?;
    if ca_key.public_key_bytes() != ca_parsed.spki_pub_bytes {
        return Err("CA private key does not match CA certificate public key".to_string());
    }

    let authority_ski: [u8; 20] = match ca_parsed.ski.as_deref() {
        Some(bytes) if bytes.len() == 20 => {
            let mut arr = [0u8; 20];
            arr.copy_from_slice(bytes);
            arr
        }
        _ => compute_ski(ca_parsed.spki_pub_bytes),
    };

    let (leaf_key, leaf_pkcs8) = SigningKey::generate(alg, &rng)?;
    build_signed_cert(
        &leaf_key,
        leaf_pkcs8,
        &ca_key,
        ca_parsed.subject_raw,
        &authority_ski,
        cn,
        role,
        san_dns,
        san_ips,
        days,
        &rng,
    )
}

/// Inspects a PEM-encoded X.509 certificate and returns subject CN, fingerprint, expiry, and CA flag.
pub fn inspect_cert_pem(cert_pem: &str) -> Result<CertMeta, String> {
    let der = decode_pem_block(cert_pem, "CERTIFICATE")?;
    let parsed = parse_cert_der(&der)?;
    let now = now_unix_secs();
    let remaining_secs = parsed.not_after_secs - now;
    let days_until_expiry = remaining_secs.div_euclid(86_400);
    let expired = remaining_secs <= 0;
    Ok(CertMeta {
        fingerprint_sha256: lattice_core::sha256_hex(&der),
        subject_cn: parsed.subject_cn,
        not_after_rfc3339: unix_secs_to_rfc3339(parsed.not_after_secs),
        days_until_expiry,
        is_ca: parsed.is_ca,
        expired,
    })
}

fn verify_cert_signature(cert: &ParsedCert<'_>, issuer_pub_bytes: &[u8]) -> Result<(), String> {
    let verifier = if cert.sig_alg_oid == OID_ECDSA_WITH_SHA256 {
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, issuer_pub_bytes)
    } else if cert.sig_alg_oid == OID_ED25519 {
        UnparsedPublicKey::new(&ED25519, issuer_pub_bytes)
    } else {
        return Err("unsupported certificate signature algorithm".to_string());
    };
    verifier
        .verify(cert.tbs_raw, cert.sig_bytes)
        .map_err(|_| "certificate signature verification against CA failed".to_string())
}

/// Validates an mTLS bundle (`ca_pem`, `cert_pem`, `key_pem`) for `role`:
/// - Parses certificates & private key via `rustls_pki_types`
/// - Verifies cryptographic signature against CA & expiry
/// - Tests constructing strict TLS 1.3 `rustls::ServerConfig` / `ClientConfig` to prove key matches cert
pub fn validate_mtls_bundle(
    ca_pem: &str,
    cert_pem: &str,
    key_pem: &str,
    role: CertRole,
) -> Result<CertMeta, String> {
    let meta = inspect_cert_pem(cert_pem)?;
    if meta.expired {
        return Err(format!(
            "certificate '{}' expired at {}",
            meta.subject_cn, meta.not_after_rfc3339
        ));
    }

    let cert_der = decode_pem_block(cert_pem, "CERTIFICATE")?;
    let cert_parsed = parse_cert_der(&cert_der)?;

    // Reject not-yet-valid certificates (allowing 60s clock-skew grace)
    let now = now_unix_secs();
    if now + 60 < cert_parsed.not_before_secs {
        return Err(format!(
            "certificate '{}' is not yet valid (notBefore {})",
            meta.subject_cn,
            unix_secs_to_rfc3339(cert_parsed.not_before_secs)
        ));
    }

    // Parse ALL CERTIFICATE blocks in ca_pem to support multi-CA rotation bundles
    let ca_ders = decode_all_pem_blocks(ca_pem, "CERTIFICATE")?;
    let mut ca_parsed_list = Vec::with_capacity(ca_ders.len());
    for ca_der in &ca_ders {
        let ca_parsed = parse_cert_der(ca_der)?;
        if !ca_parsed.is_ca {
            return Err("CA certificate does not have BasicConstraints CA:TRUE".to_string());
        }
        ca_parsed_list.push(ca_parsed);
    }

    // Verify cryptographic signature against ANY CA certificate in the bundle
    let sig_valid = ca_parsed_list
        .iter()
        .any(|ca| verify_cert_signature(&cert_parsed, ca.spki_pub_bytes).is_ok());
    if !sig_valid {
        return Err("certificate signature verification against CA failed".to_string());
    }

    let ca_certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid CA PEM: {e}"))?;
    if ca_certs.is_empty() {
        return Err("no CA certificate found in PEM".to_string());
    }
    let mut roots = RootCertStore::empty();
    for c in ca_certs {
        roots
            .add(c)
            .map_err(|e| format!("failed to add CA cert to root store: {e}"))?;
    }

    let leaf_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(cert_pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("invalid certificate PEM: {e}"))?;
    if leaf_certs.is_empty() {
        return Err("no certificate found in PEM".to_string());
    }

    let provider = crate::tls::ring_crypto_provider();

    match role {
        CertRole::Ca => {
            if !meta.is_ca {
                return Err("expected CA certificate (CA:TRUE)".to_string());
            }
            let rng = SystemRandom::new();
            let key_der = Zeroizing::new(decode_pem_block(key_pem, "PRIVATE KEY")?);
            let kp = SigningKey::from_pkcs8_der(&key_der, &rng)?;
            if kp.public_key_bytes() != cert_parsed.spki_pub_bytes {
                return Err("CA private key does not match CA certificate".to_string());
            }
            // Also verify rustls_pki_types parses the private key
            let _ = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                .map_err(|e| format!("invalid CA private key PEM: {e}"))?;
        }
        CertRole::Server | CertRole::Peer => {
            if meta.is_ca {
                return Err("leaf certificate must not have CA:TRUE".to_string());
            }
            let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                .map_err(|e| format!("invalid private key PEM: {e}"))?;
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots.clone()), provider.clone())
                    .build()
                    .map_err(|e| format!("failed to build WebPkiClientVerifier: {e}"))?;
            rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| format!("TLS 1.3 server config error: {e}"))?
                .with_client_cert_verifier(verifier)
                .with_single_cert(leaf_certs.clone(), key)
                .map_err(|e| format!("server cert/key mismatch or invalid chain: {e}"))?;

            if role == CertRole::Peer {
                let key2 = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                    .map_err(|e| format!("invalid private key PEM: {e}"))?;
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])
                    .map_err(|e| format!("TLS 1.3 client config error: {e}"))?
                    .with_root_certificates(roots)
                    .with_client_auth_cert(leaf_certs, key2)
                    .map_err(|e| format!("peer client auth cert/key mismatch: {e}"))?;
            }
        }
        CertRole::Client => {
            if meta.is_ca {
                return Err("client certificate must not have CA:TRUE".to_string());
            }
            let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
                .map_err(|e| format!("invalid private key PEM: {e}"))?;
            rustls::ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .map_err(|e| format!("TLS 1.3 client config error: {e}"))?
                .with_root_certificates(roots)
                .with_client_auth_cert(leaf_certs, key)
                .map_err(|e| format!("client cert/key mismatch or invalid chain: {e}"))?;
        }
    }

    Ok(meta)
}

fn reject_if_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to operate on symlink path: {}",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to stat {}: {e}", path.display())),
    }
}

/// Normalizes well-known macOS system root symlinks (`/tmp` -> `/private/tmp`, `/var` -> `/private/var`)
/// when inspecting parent directories so atomic writes under `/tmp/...` or `/var/folders/...` succeed
/// while still strictly rejecting any user-created symlink on the parent or target file itself.
fn normalize_known_os_system_symlink(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        for (alias, real) in [("/tmp", "/private/tmp"), ("/var", "/private/var")] {
            let alias_path = Path::new(alias);
            if path == alias_path {
                return PathBuf::from(real);
            }
            if let Ok(rest) = path.strip_prefix(alias_path) {
                return Path::new(real).join(rest);
            }
        }
    }
    path.to_path_buf()
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    let check_dir = normalize_known_os_system_symlink(dir);
    reject_if_symlink(&check_dir)?;
    fs::create_dir_all(&check_dir)
        .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    reject_if_symlink(&check_dir)?;
    #[cfg(unix)]
    fs::set_permissions(&check_dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("failed to chmod 0700 {}: {e}", dir.display()))?;
    Ok(())
}

/// Atomically writes PEM/secret data to `path` with explicit Unix `mode`, rejecting symlinks.
pub fn write_pem_atomic(path: &Path, data: &[u8], mode: u32) -> Result<(), String> {
    reject_if_symlink(path)?;
    let raw_parent = path
        .parent()
        .ok_or_else(|| format!("path has no parent directory: {}", path.display()))?;
    let parent = normalize_known_os_system_symlink(raw_parent);
    reject_if_symlink(&parent)?;
    if !parent.exists() {
        fs::create_dir_all(&parent)
            .map_err(|e| format!("failed to create parent {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid file name: {}", path.display()))?;
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let target_path = parent.join(file_name);

    let write_res = (|| -> Result<(), String> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(mode);
        #[cfg(not(unix))]
        let _ = mode;
        let mut f = opts
            .open(&tmp_path)
            .map_err(|e| format!("failed to create temp file {}: {e}", tmp_path.display()))?;
        f.write_all(data)
            .map_err(|e| format!("failed to write {}: {e}", tmp_path.display()))?;
        f.sync_all()
            .map_err(|e| format!("failed to sync {}: {e}", tmp_path.display()))?;
        drop(f);
        reject_if_symlink(&target_path)?;
        reject_if_symlink(path)?;
        #[cfg(windows)]
        {
            if fs::rename(&tmp_path, &target_path).is_err() {
                let _ = fs::remove_file(&target_path);
                fs::rename(&tmp_path, &target_path).map_err(|e| {
                    format!(
                        "failed to rename {} -> {}: {e}",
                        tmp_path.display(),
                        target_path.display()
                    )
                })?;
            }
        }
        #[cfg(not(windows))]
        fs::rename(&tmp_path, &target_path).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {e}",
                tmp_path.display(),
                target_path.display()
            )
        })?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Initializes a complete local Lattice mTLS PKI directory (`0700`) with `ca`, `daemon`, `ui`, and `cli` certs.
pub fn init_pki_dir(
    dir: &Path,
    machine_id: &str,
    ca_days: u32,
    leaf_days: u32,
    alg: KeyAlg,
    force: bool,
) -> Result<PkiInitResult, String> {
    ensure_private_dir(dir)?;

    let ca_crt_path = dir.join("ca.crt");
    let ca_key_path = dir.join("ca.key");
    if !force && (ca_crt_path.exists() || ca_key_path.exists()) {
        return Err(format!(
            "PKI already initialized at {} (pass force=true to re-initialize)",
            dir.display()
        ));
    }

    let suffix = machine_id.trim();
    let ca_cn = if suffix.is_empty() {
        "Lattice Local CA".to_string()
    } else {
        format!("Lattice Local CA ({suffix})")
    };
    let daemon_cn = if suffix.is_empty() {
        "lattice-daemon".to_string()
    } else {
        format!("lattice-daemon.{suffix}")
    };
    let ui_cn = if suffix.is_empty() {
        "lattice-ui".to_string()
    } else {
        format!("lattice-ui.{suffix}")
    };
    let cli_cn = if suffix.is_empty() {
        "lattice-cli".to_string()
    } else {
        format!("lattice-cli.{suffix}")
    };

    let ca = generate_ca(&ca_cn, ca_days, alg)?;
    let daemon = issue_leaf(
        &ca.cert_pem,
        &ca.key_pem,
        &daemon_cn,
        CertRole::Peer,
        &[],
        &[],
        leaf_days,
        alg,
    )?;
    let ui = issue_leaf(
        &ca.cert_pem,
        &ca.key_pem,
        &ui_cn,
        CertRole::Peer,
        &[],
        &[],
        leaf_days,
        alg,
    )?;
    let cli = issue_leaf(
        &ca.cert_pem,
        &ca.key_pem,
        &cli_cn,
        CertRole::Client,
        &[],
        &[],
        leaf_days,
        alg,
    )?;

    write_pem_atomic(&ca_crt_path, ca.cert_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&ca_key_path, ca.key_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("daemon.crt"), daemon.cert_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("daemon.key"), daemon.key_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("ui.crt"), ui.cert_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("ui.key"), ui.key_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("cli.crt"), cli.cert_pem.as_bytes(), 0o600)?;
    write_pem_atomic(&dir.join("cli.key"), cli.key_pem.as_bytes(), 0o600)?;

    Ok(PkiInitResult {
        tls_dir: dir.to_path_buf(),
        ca_fingerprint_sha256: ca.fingerprint_sha256,
        daemon_fingerprint_sha256: daemon.fingerprint_sha256,
        ui_fingerprint_sha256: ui.fingerprint_sha256,
        cli_fingerprint_sha256: cli.fingerprint_sha256,
        files: vec![
            "ca.crt".to_string(),
            "ca.key".to_string(),
            "daemon.crt".to_string(),
            "daemon.key".to_string(),
            "ui.crt".to_string(),
            "ui.key".to_string(),
            "cli.crt".to_string(),
            "cli.key".to_string(),
        ],
    })
}

fn validate_cert_stem(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err("certificate name must be 1..=64 characters".to_string());
    }
    if name.starts_with('.') || name.contains("..") {
        return Err("certificate name must not start with '.' or contain '..'".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(
            "certificate name may contain only ASCII alphanumeric, '-', '_', and '.'".to_string(),
        );
    }
    Ok(())
}

/// Issues a new leaf certificate signed by `ca_dir/ca.key` into `out_dir`.
/// Copies `ca.crt` + writes `<name>.crt` & `<name>.key` (`0600`); NEVER copies `ca.key`!
#[allow(clippy::too_many_arguments)]
pub fn issue_to_dir(
    ca_dir: &Path,
    name: &str,
    role: CertRole,
    san_dns: &[String],
    san_ips: &[IpAddr],
    days: u32,
    alg: KeyAlg,
    out_dir: &Path,
) -> Result<GeneratedCert, String> {
    validate_cert_stem(name)?;
    if name == "ca" {
        return Err("refusing to issue leaf named 'ca'".to_string());
    }
    reject_if_symlink(ca_dir)?;
    let ca_crt_path = ca_dir.join("ca.crt");
    let ca_key_path = ca_dir.join("ca.key");
    reject_if_symlink(&ca_crt_path)?;
    reject_if_symlink(&ca_key_path)?;

    let ca_cert_pem = fs::read_to_string(&ca_crt_path)
        .map_err(|e| format!("failed to read {}: {e}", ca_crt_path.display()))?;
    let ca_key_pem = Zeroizing::new(
        fs::read_to_string(&ca_key_path)
            .map_err(|e| format!("failed to read {}: {e}", ca_key_path.display()))?,
    );

    let issued = issue_leaf(
        &ca_cert_pem,
        &ca_key_pem,
        name,
        role,
        san_dns,
        san_ips,
        days,
        alg,
    )?;

    ensure_private_dir(out_dir)?;
    let out_ca_crt = out_dir.join("ca.crt");
    if out_dir != ca_dir || !out_ca_crt.exists() {
        write_pem_atomic(&out_ca_crt, ca_cert_pem.as_bytes(), 0o600)?;
    }
    write_pem_atomic(
        &out_dir.join(format!("{name}.crt")),
        issued.cert_pem.as_bytes(),
        0o600,
    )?;
    write_pem_atomic(
        &out_dir.join(format!("{name}.key")),
        issued.key_pem.as_bytes(),
        0o600,
    )?;

    Ok(issued)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_mtls_bundle_rejects_not_yet_valid_certificate() {
        let ca = generate_ca("Future Test CA", 365, KeyAlg::P256).unwrap();
        let rng = SystemRandom::new();
        let ca_der = decode_pem_block(&ca.cert_pem, "CERTIFICATE").unwrap();
        let ca_parsed = parse_cert_der(&ca_der).unwrap();
        let ca_key_der = Zeroizing::new(decode_pem_block(&ca.key_pem, "PRIVATE KEY").unwrap());
        let ca_key = SigningKey::from_pkcs8_der(&ca_key_der, &rng).unwrap();
        let authority_ski = compute_ski(ca_parsed.spki_pub_bytes);

        let (leaf_key, leaf_pkcs8) = SigningKey::generate(KeyAlg::P256, &rng).unwrap();
        let now = now_unix_secs();
        let future_leaf = build_signed_cert_with_window(
            &leaf_key,
            leaf_pkcs8,
            &ca_key,
            ca_parsed.subject_raw,
            &authority_ski,
            "future-leaf",
            CertRole::Server,
            &[],
            &[],
            now + 3600,
            now + 86_400,
            &rng,
        )
        .unwrap();

        let err = validate_mtls_bundle(
            &ca.cert_pem,
            &future_leaf.cert_pem,
            &future_leaf.key_pem,
            CertRole::Server,
        )
        .unwrap_err();
        assert!(
            err.contains("not yet valid"),
            "expected not-yet-valid error, got: {err}"
        );
    }

    #[test]
    fn validate_mtls_bundle_accepts_multi_ca_rotation_bundle() {
        let ca1 = generate_ca("Rotation CA 1", 365, KeyAlg::P256).unwrap();
        let ca2 = generate_ca("Rotation CA 2", 365, KeyAlg::Ed25519).unwrap();
        let ca_untrusted = generate_ca("Untrusted CA 3", 365, KeyAlg::P256).unwrap();

        let leaf_from_ca2 = issue_leaf(
            &ca2.cert_pem,
            &ca2.key_pem,
            "rotated-peer",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::Ed25519,
        )
        .unwrap();
        let leaf_untrusted = issue_leaf(
            &ca_untrusted.cert_pem,
            &ca_untrusted.key_pem,
            "rogue-peer",
            CertRole::Peer,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();

        // Concatenated CA bundle where the signing CA is the SECOND block
        let ca_bundle = format!("{}{}", ca1.cert_pem, ca2.cert_pem);
        let meta = validate_mtls_bundle(
            &ca_bundle,
            &leaf_from_ca2.cert_pem,
            &leaf_from_ca2.key_pem,
            CertRole::Peer,
        )
        .expect("leaf signed by second CA in bundle must validate");
        assert_eq!(meta.subject_cn, "rotated-peer");

        // Leaf signed by CA not in bundle MUST fail
        let err = validate_mtls_bundle(
            &ca_bundle,
            &leaf_untrusted.cert_pem,
            &leaf_untrusted.key_pem,
            CertRole::Peer,
        )
        .unwrap_err();
        assert!(
            err.contains("signature verification"),
            "expected signature verification error, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_pem_atomic_writes_0600_and_rejects_target_or_parent_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let ok_file = tmp.path().join("secret.pem");
        write_pem_atomic(&ok_file, b"PEMDATA", 0o600).unwrap();
        assert_eq!(fs::read(&ok_file).unwrap(), b"PEMDATA");
        let mode = fs::symlink_metadata(&ok_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Symlinked target file must be rejected
        let target_link = tmp.path().join("link.pem");
        std::os::unix::fs::symlink(&ok_file, &target_link).unwrap();
        assert!(write_pem_atomic(&target_link, b"EVIL", 0o600).is_err());

        // Symlinked parent directory must be rejected
        let real_sub = tmp.path().join("real_sub");
        fs::create_dir(&real_sub).unwrap();
        let link_sub = tmp.path().join("link_sub");
        std::os::unix::fs::symlink(&real_sub, &link_sub).unwrap();
        assert!(write_pem_atomic(&link_sub.join("out.pem"), b"EVIL", 0o600).is_err());
    }
}
