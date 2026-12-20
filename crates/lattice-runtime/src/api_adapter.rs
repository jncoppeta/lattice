use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lattice_core::utc::UtcDateTime;
use lattice_storage::{AdapterCursorState, ApiAdapterConfig, Storage, WorkQueuePushInput};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

use crate::http_codec::{decode_content_encoding, parse_retry_after_ms};
use crate::pipeline_transform::{
    MachineQueueRef, apply_transform, eval_filter, evaluate_routes,
    extract_dot_path as extract_dot_path_opt, parse_machine_queue_ref,
};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AdapterInvokeRequest {
    pub adapter_name: String,
    #[serde(default)]
    pub vars: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default)]
    pub body_b64: Option<String>,
    #[serde(default)]
    pub target_queue_override: Option<String>,
    #[serde(default)]
    pub skip_enqueue: bool,
    #[serde(default)]
    pub use_cursor: bool,
    #[serde(default)]
    pub cursor_scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteEnqueueIntent {
    pub machine: String,
    pub queue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    pub job_type: String,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterInvokeResult {
    pub adapter: String,
    pub protocol: String,
    pub method: String,
    pub url: String,
    pub status_code: u16,
    pub ok: bool,
    pub latency_ms: i64,
    pub schema_valid: bool,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_queue: Option<String>,
    pub enqueued_count: usize,
    pub deduplicated_count: usize,
    pub job_ids: Vec<String>,
    #[serde(default)]
    pub pages_fetched: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub not_modified: bool,
    #[serde(default)]
    pub filtered_out: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_enqueues: Vec<RemoteEnqueueIntent>,
}

// ── Per-Adapter Circuit Breaker Registry ──────────────────────────────────────

const DEFAULT_CIRCUIT_FAILURE_THRESHOLD: u32 = 5;
const DEFAULT_CIRCUIT_OPEN_DURATION: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Default)]
struct CircuitBreakerState {
    consecutive_failures: u32,
    opened_at: Option<Instant>,
    half_open_in_flight: bool,
}

/// Per-adapter circuit breaker registry. Opens after `failure_threshold` (default 5)
/// consecutive upstream failures for `open_duration` (default 30s), then allows a
/// single half-open probe before closing or re-opening.
pub struct AdapterResilienceRegistry {
    failure_threshold: u32,
    open_duration: Duration,
    breakers: Mutex<HashMap<String, CircuitBreakerState>>,
}

impl Default for AdapterResilienceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AdapterResilienceRegistry {
    pub fn new() -> Self {
        Self::with_config(
            DEFAULT_CIRCUIT_FAILURE_THRESHOLD,
            DEFAULT_CIRCUIT_OPEN_DURATION,
        )
    }

    pub fn with_config(failure_threshold: u32, open_duration: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            open_duration,
            breakers: Mutex::new(HashMap::new()),
        }
    }

    pub fn check_allow(&self, adapter_name: &str) -> Result<(), String> {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.get_mut(adapter_name) else {
            return Ok(());
        };
        if let Some(opened_at) = state.opened_at {
            let elapsed = opened_at.elapsed();
            if elapsed < self.open_duration {
                let remaining = self.open_duration.saturating_sub(elapsed).as_secs().max(1);
                return Err(format!(
                    "circuit breaker open for adapter '{adapter_name}' ({remaining}s remaining)"
                ));
            }
            if state.half_open_in_flight {
                return Err(format!(
                    "circuit breaker half-open probe already in flight for adapter '{adapter_name}'"
                ));
            }
            state.half_open_in_flight = true;
        }
        Ok(())
    }

    /// Acquires a circuit-breaker permit wrapped in an RAII drop guard.
    /// Guarantees any half-open probe slot is ALWAYS released on non-5xx errors,
    /// policy errors, panics, or dropped/cancelled futures.
    pub fn acquire_permit<'a>(
        &'a self,
        adapter_name: &str,
    ) -> Result<CircuitBreakerGuard<'a>, String> {
        self.check_allow(adapter_name)?;
        Ok(CircuitBreakerGuard {
            registry: self,
            adapter_name: adapter_name.to_string(),
            settled: false,
        })
    }

    pub fn release_half_open(&self, adapter_name: &str) {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get_mut(adapter_name)
            && state.half_open_in_flight
        {
            state.half_open_in_flight = false;
        }
    }

    pub fn record_success(&self, adapter_name: &str) {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.get_mut(adapter_name) {
            state.consecutive_failures = 0;
            state.opened_at = None;
            state.half_open_in_flight = false;
        }
    }

    pub fn record_failure(&self, adapter_name: &str) {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.entry(adapter_name.to_string()).or_default();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if state.half_open_in_flight || state.consecutive_failures >= self.failure_threshold {
            state.opened_at = Some(Instant::now());
            state.half_open_in_flight = false;
        }
    }

    pub fn is_open(&self, adapter_name: &str) -> bool {
        let guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(state) = guard.get(adapter_name) else {
            return false;
        };
        state
            .opened_at
            .is_some_and(|t| t.elapsed() < self.open_duration)
    }

    pub fn reset(&self, adapter_name: &str) {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(adapter_name);
    }

    pub fn reset_all(&self) {
        let mut guard = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

/// RAII guard for circuit breaker permits. Releases any in-flight half-open probe
/// automatically if dropped without an explicit `record_success` or `record_failure`.
pub struct CircuitBreakerGuard<'a> {
    registry: &'a AdapterResilienceRegistry,
    adapter_name: String,
    settled: bool,
}

impl<'a> CircuitBreakerGuard<'a> {
    pub fn record_success(&mut self) {
        self.registry.record_success(&self.adapter_name);
        self.settled = true;
    }

    pub fn record_failure(&mut self) {
        self.registry.record_failure(&self.adapter_name);
        self.settled = true;
    }
}

impl Drop for CircuitBreakerGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.registry.release_half_open(&self.adapter_name);
        }
    }
}

static GLOBAL_RESILIENCE_REGISTRY: OnceLock<AdapterResilienceRegistry> = OnceLock::new();

pub fn global_resilience_registry() -> &'static AdapterResilienceRegistry {
    GLOBAL_RESILIENCE_REGISTRY.get_or_init(AdapterResilienceRegistry::new)
}

// ── Minimal Pure-Rust Base64 & Protobuf Wire Helpers (Zero External Crates) ──

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn b64_decode(raw: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = raw
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".into());
    }
    let val = |c: u8| -> Result<u8, String> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 char '{}'", c as char)),
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    for chunk in clean.chunks(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn decode_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut res = 0u64;
    let mut shift = 0u32;
    while *pos < bytes.len() && shift < 64 {
        let b = bytes[*pos];
        *pos += 1;
        res |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(res);
        }
        shift += 7;
    }
    None
}

fn encode_protobuf_named_value(tag: u64, val: &Value, out: &mut Vec<u8>) -> Result<(), String> {
    match val {
        Value::Null => Ok(()),
        Value::Bool(b) => {
            encode_varint(tag << 3, out);
            encode_varint(u64::from(*b), out);
            Ok(())
        }
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                encode_varint(tag << 3, out);
                encode_varint(u, out);
            } else if let Some(i) = n.as_i64() {
                encode_varint(tag << 3, out);
                encode_varint(i as u64, out);
            } else if let Some(f) = n.as_f64() {
                encode_varint((tag << 3) | 1, out);
                out.extend_from_slice(&f.to_bits().to_le_bytes());
            } else {
                return Err(format!("unsupported protobuf numeric value for tag {tag}"));
            }
            Ok(())
        }
        Value::String(s) => {
            encode_varint((tag << 3) | 2, out);
            encode_varint(s.len() as u64, out);
            out.extend_from_slice(s.as_bytes());
            Ok(())
        }
        Value::Array(arr) => {
            for elem in arr {
                encode_protobuf_named_value(tag, elem, out)?;
            }
            Ok(())
        }
        Value::Object(obj) => {
            if let Some(b64) = obj.get("b64").and_then(|v| v.as_str()) {
                let raw = b64_decode(b64)?;
                encode_varint((tag << 3) | 2, out);
                encode_varint(raw.len() as u64, out);
                out.extend_from_slice(&raw);
                Ok(())
            } else {
                let encoded = serde_json::to_vec(val)
                    .map_err(|e| format!("failed to serialize protobuf object field {tag}: {e}"))?;
                encode_varint((tag << 3) | 2, out);
                encode_varint(encoded.len() as u64, out);
                out.extend_from_slice(&encoded);
                Ok(())
            }
        }
    }
}

/// Encodes a declarative JSON Protobuf field list (`{ "fields": [{ "tag": 1, "wire": "string"|"varint"|"bytes", "value": ... }] }`)
/// into genuine Protobuf binary wire format (zero external `protoc` required!).
pub fn encode_protobuf_from_json(spec: &Value) -> Result<Vec<u8>, String> {
    encode_protobuf_from_json_with_fields(spec, &BTreeMap::new())
}

/// Encodes Protobuf wire bytes from either `{ raw_b64 }`, `{ fields: [...] }`, OR a named
/// JSON object (`{"ticket_id": "T-1", "count": 42}`) mapped back to numeric wire tags using
/// `proto_fields`.
pub fn encode_protobuf_from_json_with_fields(
    spec: &Value,
    proto_fields: &BTreeMap<u32, String>,
) -> Result<Vec<u8>, String> {
    if let Some(b64) = spec.get("raw_b64").and_then(|v| v.as_str()) {
        return b64_decode(b64);
    }

    let name_to_tag: HashMap<&str, u32> = proto_fields
        .iter()
        .map(|(&tag, name)| (name.as_str(), tag))
        .collect();

    if let Some(fields) = spec.get("fields").and_then(|v| v.as_array()) {
        let mut out = Vec::new();
        for f in fields {
            let tag = if let Some(t) = f["tag"].as_u64() {
                t
            } else if let Some(name) = f["name"].as_str() {
                let Some(&t) = name_to_tag.get(name) else {
                    return Err(format!(
                        "protobuf field name '{name}' not found in adapter.proto_fields"
                    ));
                };
                u64::from(t)
            } else {
                return Err("protobuf field missing integer 'tag' (or mapped 'name')".into());
            };
            let wire = f["wire"].as_str().unwrap_or("string").to_ascii_lowercase();
            match wire.as_str() {
                "varint" | "int" | "int64" | "uint64" | "bool" => {
                    encode_varint(tag << 3, &mut out);
                    let n = if let Some(b) = f["value"].as_bool() {
                        u64::from(b)
                    } else if let Some(u) = f["value"].as_u64() {
                        u
                    } else if let Some(i) = f["value"].as_i64() {
                        i as u64
                    } else {
                        0
                    };
                    encode_varint(n, &mut out);
                }
                "bytes" => {
                    encode_varint((tag << 3) | 2, &mut out);
                    let raw = if let Some(s) = f["value"].as_str() {
                        b64_decode(s)?
                    } else {
                        Vec::new()
                    };
                    encode_varint(raw.len() as u64, &mut out);
                    out.extend_from_slice(&raw);
                }
                _ => {
                    // length-delimited UTF-8 string (wire type 2)
                    encode_varint((tag << 3) | 2, &mut out);
                    let s = f["value"].as_str().unwrap_or("");
                    encode_varint(s.len() as u64, &mut out);
                    out.extend_from_slice(s.as_bytes());
                }
            }
        }
        return Ok(out);
    }

    if !proto_fields.is_empty()
        && let Some(obj) = spec.as_object()
    {
        let mut tagged: Vec<(u32, &Value)> = Vec::with_capacity(obj.len());
        for (k, v) in obj {
            let Some(&tag) = name_to_tag.get(k.as_str()) else {
                return Err(format!(
                    "unknown protobuf field '{k}' not configured in adapter.proto_fields"
                ));
            };
            tagged.push((tag, v));
        }
        tagged.sort_by_key(|(tag, _)| *tag);
        let mut out = Vec::new();
        for (tag, val) in tagged {
            encode_protobuf_named_value(u64::from(tag), val, &mut out)?;
        }
        return Ok(out);
    }

    Err(
        "protobuf body must provide `body_b64`, `{ raw_b64 }`, `{ fields: [{ tag, wire, value }] }`, or named object keys matching `proto_fields`".into(),
    )
}

/// Decodes Protobuf wire bytes into a structured JSON object `{ raw_b64, byte_len, fields: { "<tag>": ... } }`.
pub fn decode_protobuf_to_json(bytes: &[u8]) -> Value {
    const MAX_PROTOBUF_FIELDS: usize = 100_000;
    let mut pos = 0usize;
    let mut decoded_count = 0usize;
    let mut fields = serde_json::Map::new();
    while pos < bytes.len() && decoded_count < MAX_PROTOBUF_FIELDS {
        decoded_count += 1;
        let Some(key) = decode_varint(bytes, &mut pos) else {
            break;
        };
        let tag = key >> 3;
        let wire_type = key & 0x7;
        let val = match wire_type {
            0 => match decode_varint(bytes, &mut pos) {
                Some(v) => json!(v),
                None => break,
            },
            1 => {
                let Some(end) = pos.checked_add(8) else {
                    break;
                };
                if end > bytes.len() {
                    break;
                }
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&bytes[pos..end]);
                pos = end;
                json!(u64::from_le_bytes(arr))
            }
            2 => {
                let Some(len) = decode_varint(bytes, &mut pos).and_then(|l| usize::try_from(l).ok())
                else {
                    break;
                };
                let Some(end) = pos.checked_add(len) else {
                    break;
                };
                if end > bytes.len() {
                    break;
                }
                let slice = &bytes[pos..end];
                pos = end;
                match std::str::from_utf8(slice) {
                    Ok(s) if !s.bytes().any(|b| b < 0x09) => json!(s),
                    _ => json!({ "b64": b64_encode(slice) }),
                }
            }
            5 => {
                let Some(end) = pos.checked_add(4) else {
                    break;
                };
                if end > bytes.len() {
                    break;
                }
                let mut arr = [0u8; 4];
                arr.copy_from_slice(&bytes[pos..end]);
                pos = end;
                json!(u32::from_le_bytes(arr))
            }
            _ => break,
        };
        let k = tag.to_string();
        if let Some(existing) = fields.get_mut(&k) {
            if let Some(arr) = existing.as_array_mut() {
                arr.push(val);
            } else {
                let prev = existing.take();
                *existing = Value::Array(vec![prev, val]);
            }
        } else {
            fields.insert(k, val);
        }
    }
    json!({
        "raw_b64": b64_encode(bytes),
        "byte_len": bytes.len(),
        "fields": Value::Object(fields),
    })
}

/// Decodes Protobuf wire bytes and, when `proto_fields` is non-empty, adds a `named_fields`
/// map keyed by field name while preserving `fields` keyed by numeric tag for backwards compatibility.
pub fn decode_protobuf_to_json_with_fields(
    bytes: &[u8],
    proto_fields: &BTreeMap<u32, String>,
) -> Value {
    let mut val = decode_protobuf_to_json(bytes);
    if !proto_fields.is_empty()
        && let Some(fields_obj) = val.get("fields").and_then(|v| v.as_object())
    {
        let mut named = serde_json::Map::new();
        for (&tag, name) in proto_fields {
            if let Some(fv) = fields_obj.get(&tag.to_string()) {
                named.insert(name.clone(), fv.clone());
            }
        }
        val["named_fields"] = Value::Object(named);
    }
    val
}

// ── Security Helpers, URL Parsing, Template Substitution & HTTP Framing ───────

const MAX_ADAPTER_RESPONSE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB cap against memory DoS
const MAX_SPLIT_ARRAY_JOBS: usize = 1000;

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn validate_no_ctl(field: &str, val: &str) -> Result<(), String> {
    if val
        .bytes()
        .any(|b| b == b'\r' || b == b'\n' || b == 0 || (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(format!(
            "{field} contains illegal control or CRLF characters"
        ));
    }
    Ok(())
}

fn validate_http_header_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
    {
        return Err(format!("invalid HTTP header name '{name}'"));
    }
    Ok(())
}

fn percent_encode_url_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        // Encode '.' as '%2E' too so '.' / '..' vars cannot traverse upstream URL paths.
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h == "localhost" || h == "localhost." {
        return true;
    }
    if let Ok(ip) = h.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

fn is_forbidden_framing_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "te"
            | "upgrade"
            | "trailer"
    )
}

fn is_sensitive_cross_origin_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "x-api-key" | "x-auth-token"
    )
}

fn is_private_or_loopback_v4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 0 // 0.0.0.0/8 ("this host on this network", routes to loopback on Linux)
        || v4.is_loopback() // 127.0.0.0/8
        || v4.is_private() // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local() // 169.254/16
        || v4.is_unspecified() // 0.0.0.0
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64.0.0/10
}

fn is_blocked_transition_or_sitelocal_v6(v6: std::net::Ipv6Addr) -> bool {
    let segs = v6.segments();
    // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052)
    (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0; 4])
        // NAT64 local-use prefix 64:ff9b:1::/48 (RFC 8215)
        || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
        // SIIT IPv4-translated ::ffff:0:0:0/96 (RFC 2765)
        || (segs[0..4] == [0; 4] && segs[4] == 0xffff && segs[5] == 0x0000)
        // 6to4 2002::/16 (RFC 3056)
        || segs[0] == 0x2002
        // Teredo 2001:0000::/32 (RFC 4380)
        || (segs[0] == 0x2001 && segs[1] == 0x0000)
        // Deprecated IPv6 site-local fec0::/10 (RFC 3879)
        || (segs[0] & 0xffc0) == 0xfec0
}

fn is_private_or_loopback_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_private_or_loopback_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(m) = v6.to_ipv4_mapped() {
                return is_private_or_loopback_v4(m);
            }
            if is_blocked_transition_or_sitelocal_v6(v6) {
                return true;
            }
            // IPv4-compatible IPv6 (::a.b.c.d, excluding :: and ::1)
            let segs = v6.segments();
            if segs[0..6] == [0; 6] && !(segs[6] == 0 && segs[7] <= 1) {
                let compat = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                if is_private_or_loopback_v4(compat) {
                    return true;
                }
            }
            v6.is_loopback() // ::1
                || v6.is_unspecified() // ::
                || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
                || (segs[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
        }
    }
}

fn check_redirect_ip_allowed(
    initial_was_public: bool,
    target_host: &str,
    resolved_ips: &[std::net::IpAddr],
) -> Result<(), String> {
    if initial_was_public && resolved_ips.iter().any(|&ip| is_private_or_loopback_ip(ip)) {
        return Err(format!(
            "refusing redirect from public host to loopback or private IP for '{target_host}'"
        ));
    }
    Ok(())
}

fn is_blocked_metadata_ip(ip: std::net::IpAddr) -> bool {
    let is_blocked_v4 = |v4: std::net::Ipv4Addr| -> bool {
        v4.octets()[0] == 0 // 0.0.0.0/8
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_multicast()
            || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200) // Alibaba Cloud IMDS
    };
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(m) = v6.to_ipv4_mapped() {
                return is_blocked_v4(m);
            }
            if is_blocked_transition_or_sitelocal_v6(v6) {
                return true;
            }
            // IPv4-compatible IPv6 (::a.b.c.d, excluding :: and ::1)
            let segs = v6.segments();
            if segs[0..6] == [0; 6] && !(segs[6] == 0 && segs[7] <= 1) {
                let compat = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                if is_blocked_v4(compat) {
                    return true;
                }
            }
            v6.is_unspecified()
                || v6.is_multicast()
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] == 0xfd00 && segs[1] == 0x0ec2)
        }
    }
}

/// Validates resolved DNS IP addresses for SSRF policy on every request, retry, redirect,
/// and pagination page. Rejects blocked metadata/transition prefixes, mixed public + private
/// dual-record DNS answers, and public->private transitions. Returns `Ok(has_public)`.
fn validate_resolved_ips(
    target_host: &str,
    resolved_ips: &[std::net::IpAddr],
    session_was_public: bool,
) -> Result<bool, String> {
    if resolved_ips.iter().any(|&ip| is_blocked_metadata_ip(ip)) {
        return Err(format!(
            "refusing outbound adapter call to blocked metadata, 0.0.0.0/8, or IPv6 transition IP for '{target_host}'"
        ));
    }
    let has_private = resolved_ips.iter().any(|&ip| is_private_or_loopback_ip(ip));
    let has_public = resolved_ips.iter().any(|&ip| !is_private_or_loopback_ip(ip));
    if has_private && has_public {
        return Err(format!(
            "refusing outbound adapter call to '{target_host}': DNS returned mixed public and private/loopback IP addresses"
        ));
    }
    check_redirect_ip_allowed(session_was_public, target_host, resolved_ips)?;
    Ok(has_public)
}

fn scrub_secrets_bytes(raw: &[u8], secrets: &[Zeroizing<String>]) -> Vec<u8> {
    if secrets.is_empty() || raw.is_empty() {
        return raw.to_vec();
    }
    const REDACTED: &[u8] = b"[REDACTED_VAULT_SECRET]";
    let mut buf = raw.to_vec();
    for sec in secrets {
        let needle = sec.as_bytes();
        if needle.len() < 4 || needle.len() > buf.len() {
            continue;
        }
        let mut out = Vec::with_capacity(buf.len());
        let mut i = 0;
        let mut matched = false;
        while i < buf.len() {
            if i + needle.len() <= buf.len() && &buf[i..i + needle.len()] == needle {
                out.extend_from_slice(REDACTED);
                i += needle.len();
                matched = true;
            } else {
                out.push(buf[i]);
                i += 1;
            }
        }
        if matched {
            buf = out;
        }
    }
    buf
}

fn percent_encode_rfc3986(raw: &str, lower_hex: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if lower_hex {
            out.push_str(&format!("%{b:02x}"));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_encode_url_component_lower(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02x}"));
        }
    }
    out
}

fn expand_scrub_variants(base_secrets: Vec<Zeroizing<String>>) -> Vec<Zeroizing<String>> {
    let mut out: Vec<Zeroizing<String>> = Vec::with_capacity(base_secrets.len() * 8);
    let push_unique = |list: &mut Vec<Zeroizing<String>>, cand: String| {
        if cand.len() >= 4 && !list.iter().any(|existing| existing.as_str() == cand.as_str()) {
            list.push(Zeroizing::new(cand));
        }
    };
    for s in base_secrets {
        if s.len() >= 4 {
            let b64 = b64_encode(s.as_bytes());
            let b64_unpadded = b64.trim_end_matches('=').to_string();
            let b64_url = b64.replace('+', "-").replace('/', "_");
            let b64_url_unpadded = b64_url.trim_end_matches('=').to_string();
            let url_enc_up = percent_encode_url_component(s.as_str());
            let url_enc_lo = percent_encode_url_component_lower(s.as_str());
            let rfc_up = percent_encode_rfc3986(s.as_str(), false);
            let rfc_lo = percent_encode_rfc3986(s.as_str(), true);
            let form_up = rfc_up.replace("%20", "+");
            let form_lo = rfc_lo.replace("%20", "+");
            push_unique(&mut out, s.to_string());
            push_unique(&mut out, b64);
            push_unique(&mut out, b64_unpadded);
            push_unique(&mut out, b64_url);
            push_unique(&mut out, b64_url_unpadded);
            push_unique(&mut out, url_enc_up);
            push_unique(&mut out, url_enc_lo);
            push_unique(&mut out, rfc_up);
            push_unique(&mut out, rfc_lo);
            push_unique(&mut out, form_up);
            push_unique(&mut out, form_lo);
        } else if !s.is_empty() {
            out.push(s);
        }
    }
    // Scrub longest variants first so full prefixed/encoded forms redact cleanly before substrings.
    out.sort_by(|a, b| b.len().cmp(&a.len()));
    out
}

fn scrub_secrets_str(input: &str, secrets: &[Zeroizing<String>]) -> String {
    let mut out = input.to_string();
    for s in secrets {
        if s.len() >= 4 && out.contains(s.as_str()) {
            out = out.replace(s.as_str(), "[REDACTED_VAULT_SECRET]");
        }
    }
    out
}

fn scrub_secrets_value(val: &mut Value, secrets: &[Zeroizing<String>]) {
    if secrets.is_empty() {
        return;
    }
    match val {
        Value::String(s) => {
            for sec in secrets {
                if sec.len() >= 4 && s.contains(sec.as_str()) {
                    *s = s.replace(sec.as_str(), "[REDACTED_VAULT_SECRET]");
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                scrub_secrets_value(item, secrets);
            }
        }
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for k in keys {
                let scrubbed_k = scrub_secrets_str(&k, secrets);
                if let Some(mut v) = map.remove(&k) {
                    scrub_secrets_value(&mut v, secrets);
                    map.insert(scrubbed_k, v);
                }
            }
        }
        _ => {}
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(format!(
                        "adapter HTTP response exceeded maximum allowed size ({max_bytes} bytes)"
                    ));
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !out.is_empty() => {
                // Some TLS servers close TCP without a TLS close_notify after sending full body.
                break;
            }
            Err(e) => return Err(format!("response read failed: {e}")),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

impl ParsedUrl {
    fn scheme(&self) -> &'static str {
        if self.https { "https" } else { "http" }
    }

    fn origin_key(&self) -> (bool, String, u16) {
        (self.https, self.host.to_ascii_lowercase(), self.port)
    }

    fn host_authority(&self) -> String {
        if (self.https && self.port == 443) || (!self.https && self.port == 80) {
            if self.host.contains(':') {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn to_url_string(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme(),
            self.host_authority(),
            self.path_and_query
        )
    }

    fn socket_addr_str(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn parse_http_url(url: &str) -> Result<ParsedUrl, String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("URL contains illegal whitespace or control characters".into());
    }
    if url.contains('#') {
        return Err("URL fragments ('#') are not permitted in outbound adapter URLs".into());
    }
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("unsupported URL scheme in '{url}'"));
    };
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            if rest.as_bytes()[idx] == b'?' {
                (&rest[..idx], format!("/{}", &rest[idx..]))
            } else {
                (&rest[..idx], rest[idx..].to_string())
            }
        }
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') || authority.contains("{{") || authority.contains("}}") {
        return Err("URL authority cannot contain userinfo ('@') or template variables".into());
    }
    let default_port = if https { 443 } else { 80 };
    let (host, port) = if let Some(after_lb) = authority.strip_prefix('[') {
        let Some((h, tail)) = after_lb.split_once(']') else {
            return Err(format!("malformed IPv6 host in URL '{url}'"));
        };
        let p = if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>()
                .map_err(|_| format!("invalid port in URL '{url}'"))?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(format!("malformed IPv6 authority in URL '{url}'"));
        };
        (h.to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in URL '{url}'"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), default_port)
    };
    if host.is_empty() {
        return Err(format!("empty host in URL '{url}'"));
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

fn resolve_relative_url(base: &ParsedUrl, location: &str) -> Result<ParsedUrl, String> {
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err("empty redirect/pagination Location URL".into());
    }
    if trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("redirect/pagination URL contains illegal whitespace or control chars".into());
    }
    // Strip any fragment (#...) per RFC 9110 before outbound request
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed);
    let abs = if without_frag.starts_with("https://") || without_frag.starts_with("http://") {
        without_frag.to_string()
    } else if without_frag.starts_with("//") {
        format!("{}:{without_frag}", base.scheme())
    } else if without_frag.starts_with('/') {
        format!(
            "{}://{}{without_frag}",
            base.scheme(),
            base.host_authority()
        )
    } else if without_frag.starts_with('?') {
        let base_path = base
            .path_and_query
            .split('?')
            .next()
            .unwrap_or("/");
        format!(
            "{}://{}{base_path}{without_frag}",
            base.scheme(),
            base.host_authority()
        )
    } else {
        let base_path = base
            .path_and_query
            .split('?')
            .next()
            .unwrap_or("/");
        let dir = match base_path.rfind('/') {
            Some(pos) => &base_path[..=pos],
            None => "/",
        };
        format!(
            "{}://{}{dir}{without_frag}",
            base.scheme(),
            base.host_authority()
        )
    };
    parse_http_url(&abs)
}

fn append_query_param(path_and_query: &str, key: &str, val: &str) -> String {
    let sep = if path_and_query.contains('?') { '&' } else { '?' };
    format!(
        "{path_and_query}{sep}{}={}",
        percent_encode_url_component(key),
        percent_encode_url_component(val)
    )
}

fn parse_link_header_next(link_header: &str) -> Option<String> {
    // RFC 8288: <https://example.com/items?page=2>; rel="next", <...>; rel="last"
    let mut rest = link_header;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            break;
        };
        let url = after_open[..close].trim();
        let after_close = &after_open[close + 1..];
        let next_entry = after_close.find('<');
        let params_part = match next_entry {
            Some(pos) => &after_close[..pos],
            None => after_close,
        };
        let is_next = params_part.split(';').any(|param| {
            let Some((k, v)) = param.split_once('=') else {
                return false;
            };
            if !k.trim().eq_ignore_ascii_case("rel") {
                return false;
            }
            let unquoted = v.trim().trim_matches('"').trim_matches('\'');
            unquoted
                .split_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("next"))
        });
        if is_next && !url.is_empty() {
            return Some(url.to_string());
        }
        match next_entry {
            Some(pos) => rest = &after_close[pos..],
            None => break,
        }
    }
    None
}

fn interpolate_template(raw: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = raw.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{{{k}}}}}"), v);
    }
    out
}

fn interpolate_url_path(raw_path: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = raw_path.to_string();
    for (k, v) in vars {
        let encoded = percent_encode_url_component(v);
        out = out.replace(&format!("{{{{{k}}}}}"), &encoded);
    }
    out
}

fn extract_dot_path<'a>(val: &'a Value, path: &str) -> &'a Value {
    extract_dot_path_opt(val, path).unwrap_or(&Value::Null)
}

fn decode_chunked_body(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < raw.len() {
        let Some(rel_crlf) = raw[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_line = String::from_utf8_lossy(&raw[i..i + rel_crlf]);
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        i += rel_crlf + 2;
        if chunk_len == 0 {
            break;
        }
        let end = i.saturating_add(chunk_len).min(raw.len());
        let piece_len = end - i;
        if out.len().saturating_add(piece_len) > MAX_ADAPTER_RESPONSE_BYTES {
            return Err(format!(
                "adapter chunked response exceeded maximum allowed size ({MAX_ADAPTER_RESPONSE_BYTES} bytes)"
            ));
        }
        out.extend_from_slice(&raw[i..end]);
        i = end;
        if raw.get(i..i + 2) == Some(b"\r\n") {
            i += 2;
        }
    }
    Ok(out)
}

#[allow(deprecated)]
fn outbound_pqc_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    let pqc = lattice_ipc::tls::pqc_crypto_provider(false);
    let mut provider = rustls::crypto::ring::default_provider();
    // Offer hybrid post-quantum X25519MLKEM768 first, with classical X25519/SECP384R1/SECP256R1
    // fallback, while preserving full TLS 1.3 + TLS 1.2 cipher compatibility for public APIs.
    provider.kx_groups = pqc.kx_groups.clone();
    Arc::new(provider)
}

fn build_rustls_client_config(
    ca_pem: Option<&[u8]>,
    client_cert_pem: Option<&[u8]>,
    client_key_pem: Option<&[u8]>,
) -> Result<ClientConfig, String> {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if let Some(ca_bytes) = ca_pem {
        let mut added = 0usize;
        for cert in CertificateDer::pem_slice_iter(ca_bytes) {
            let der = cert.map_err(|e| format!("invalid CA PEM certificate in vault: {e}"))?;
            root_store
                .add(der)
                .map_err(|e| format!("failed to add CA cert to trust store: {e}"))?;
            added += 1;
        }
        if added == 0 {
            return Err("ca_cert_secret contained 0 valid PEM certificates".into());
        }
    }

    let builder = ClientConfig::builder_with_provider(outbound_pqc_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol config error: {e}"))?
        .with_root_certificates(root_store);

    match (client_cert_pem, client_key_pem) {
        (Some(cert_bytes), Some(key_bytes)) => {
            let mut certs = Vec::new();
            for c in CertificateDer::pem_slice_iter(cert_bytes) {
                certs.push(c.map_err(|e| format!("invalid client_cert PEM in vault: {e}"))?);
            }
            if certs.is_empty() {
                return Err("client_cert_secret contained 0 certificates".into());
            }
            let key = PrivateKeyDer::from_pem_slice(key_bytes)
                .map_err(|e| format!("invalid client_key PEM in vault: {e}"))?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("invalid mTLS client cert/key pair: {e}"))
        }
        (None, None) => Ok(builder.with_no_client_auth()),
        _ => Err(
            "mTLS requires BOTH tls.client_cert_secret and tls.client_key_secret in vault".into(),
        ),
    }
}

struct ParsedHttpResponse {
    status_code: u16,
    content_type: String,
    content_encoding: Option<String>,
    location: Option<String>,
    retry_after: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    link: Option<String>,
    raw_body: Vec<u8>,
}

fn parse_http_response(raw_resp: &[u8]) -> Result<ParsedHttpResponse, String> {
    let Some(hdr_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("malformed HTTP response (missing header terminator)".into());
    };
    let hdr_str = String::from_utf8_lossy(&raw_resp[..hdr_end]);
    let status_code = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(500);

    let mut is_chunked = false;
    let mut content_type = String::new();
    let mut content_encoding: Option<String> = None;
    let mut location: Option<String> = None;
    let mut retry_after: Option<String> = None;
    let mut etag: Option<String> = None;
    let mut last_modified: Option<String> = None;
    let mut link: Option<String> = None;

    for line in hdr_str.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let kl = k.trim().to_ascii_lowercase();
        let vt = v.trim();
        match kl.as_str() {
            "transfer-encoding" => {
                if vt.to_ascii_lowercase().contains("chunked") {
                    is_chunked = true;
                }
            }
            "content-type" => {
                content_type = vt.to_ascii_lowercase();
            }
            "content-encoding" if !vt.is_empty() => {
                content_encoding = Some(match content_encoding {
                    Some(prev) => format!("{prev}, {vt}"),
                    None => vt.to_string(),
                });
            }
            "location" if !vt.is_empty() && location.is_none() => {
                location = Some(vt.to_string());
            }
            "retry-after" if !vt.is_empty() && retry_after.is_none() => {
                retry_after = Some(vt.to_string());
            }
            "etag" if !vt.is_empty() && etag.is_none() => {
                etag = Some(vt.to_string());
            }
            "last-modified" if !vt.is_empty() && last_modified.is_none() => {
                last_modified = Some(vt.to_string());
            }
            "link" if !vt.is_empty() => {
                link = Some(match link {
                    Some(prev) => format!("{prev}, {vt}"),
                    None => vt.to_string(),
                });
            }
            _ => {}
        }
    }

    let raw_body = if is_chunked {
        decode_chunked_body(&raw_resp[hdr_end + 4..])?
    } else {
        raw_resp[hdr_end + 4..].to_vec()
    };

    Ok(ParsedHttpResponse {
        status_code,
        content_type,
        content_encoding,
        location,
        retry_after,
        etag,
        last_modified,
        link,
        raw_body,
    })
}

enum FetchError {
    Policy(String),
    Transport(String),
}

struct VaultMaterial {
    auth_header: Option<(String, Zeroizing<String>)>,
    secret_headers: Vec<(String, Zeroizing<String>)>,
    scrub_secrets: Vec<Zeroizing<String>>,
    ca_pem: Option<Zeroizing<Vec<u8>>>,
    client_cert_pem: Option<Zeroizing<Vec<u8>>>,
    client_key_pem: Option<Zeroizing<Vec<u8>>>,
}

impl VaultMaterial {
    fn has_secrets(&self) -> bool {
        self.auth_header.is_some() || !self.secret_headers.is_empty()
    }
}

fn compute_retry_delay_ms(
    adapter: &ApiAdapterConfig,
    attempt: u32,
    retry_after_header: Option<&str>,
) -> u64 {
    let max_ms = adapter.retry.retry_max_ms.clamp(100, 300_000);
    if adapter.retry.respect_retry_after
        && let Some(ra) = retry_after_header
        && let Some(ms) = parse_retry_after_ms(ra, now_epoch_secs(), max_ms)
    {
        return ms;
    }
    let base = adapter.retry.retry_base_ms.clamp(100, max_ms);
    let exp = base.saturating_mul(1u64 << attempt.min(16)).min(max_ms);
    // Bounded +/- 15% jitter derived from subsecond clock nanos (zero RNG crate needed)
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let spread = (exp / 7).max(1);
    let jitter = (nanos % (spread * 2 + 1)) as i64 - spread as i64;
    let delayed = (exp as i64).saturating_add(jitter).max(0) as u64;
    delayed.min(max_ms)
}

#[allow(clippy::too_many_arguments)]
async fn send_single_http_request(
    adapter: &ApiAdapterConfig,
    target_url: &ParsedUrl,
    method: &str,
    body_bytes: &[u8],
    content_type: &str,
    rendered_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    vault: &VaultMaterial,
    send_vault_headers: bool,
    session_was_public: &AtomicBool,
    timeout: Duration,
) -> Result<ParsedHttpResponse, FetchError> {
    let has_vault_secrets = send_vault_headers && vault.has_secrets();
    if has_vault_secrets
        && !target_url.https
        && !is_loopback_host(&target_url.host)
        && !adapter.allow_insecure_http
    {
        return Err(FetchError::Policy(format!(
            "refusing to send Vault secrets over plaintext http:// to non-loopback host '{}'; use https:// or explicitly set allow_insecure_http=true",
            target_url.host
        )));
    }

    let host_low = target_url.host.trim_end_matches('.').to_ascii_lowercase();
    if host_low == "metadata.google.internal" {
        return Err(FetchError::Policy(
            "refusing outbound adapter call to cloud metadata endpoint".into(),
        ));
    }

    let has_accept_encoding = rendered_headers
        .iter()
        .chain(extra_headers.iter())
        .any(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"));

    let mut req_head = Zeroizing::new(format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: lattice-adapter/0.1\r\nAccept: */*\r\nConnection: close\r\n",
        target_url.path_and_query,
        target_url.host_authority()
    ));
    if !has_accept_encoding {
        req_head.push_str("Accept-Encoding: gzip, deflate\r\n");
    }
    if !body_bytes.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req_head.push_str(&format!(
            "Content-Type: {content_type}\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    for (k, v) in rendered_headers {
        if !send_vault_headers && is_sensitive_cross_origin_header(k) {
            continue;
        }
        req_head.push_str(&format!("{k}: {v}\r\n"));
    }
    for (k, v) in extra_headers {
        if !send_vault_headers && is_sensitive_cross_origin_header(k) {
            continue;
        }
        req_head.push_str(&format!("{k}: {v}\r\n"));
    }
    if send_vault_headers {
        if let Some((ref hk, ref hv)) = vault.auth_header {
            req_head.push_str(&format!("{hk}: {}\r\n", hv.as_str()));
        }
        for (hk, hv) in &vault.secret_headers {
            req_head.push_str(&format!("{hk}: {}\r\n", hv.as_str()));
        }
    }
    req_head.push_str("\r\n");

    let addr = target_url.socket_addr_str();
    let raw_resp = tokio::time::timeout(timeout, async {
        let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host(&addr)
            .await
            .map_err(|e| FetchError::Transport(format!("DNS lookup for {addr} failed: {e}")))?
            .collect();
        if resolved.is_empty() {
            return Err(FetchError::Transport(format!(
                "DNS lookup returned no addresses for {addr}"
            )));
        }
        let resolved_ips: Vec<std::net::IpAddr> = resolved.iter().map(|sa| sa.ip()).collect();
        let has_public = validate_resolved_ips(
            &target_url.host,
            &resolved_ips,
            session_was_public.load(AtomicOrdering::SeqCst),
        )
        .map_err(FetchError::Policy)?;
        if has_public {
            // Pin public-session flag BEFORE TCP connect so subsequent retries,
            // redirects, and pagination pages can NEVER rebind to private/loopback IPs.
            session_was_public.store(true, AtomicOrdering::SeqCst);
        }
        if has_vault_secrets
            && !target_url.https
            && !adapter.allow_insecure_http
            && !resolved.iter().all(|sa| sa.ip().is_loopback())
        {
            return Err(FetchError::Policy(format!(
                "refusing to send Vault secrets over plaintext http:// because '{}' resolved to a non-loopback address",
                target_url.host
            )));
        }

        let pinned_addr = resolved[0];
        let tcp = TcpStream::connect(pinned_addr)
            .await
            .map_err(|e| FetchError::Transport(format!("connection to {addr} failed: {e}")))?;

        let raw = if target_url.https {
            let (cc_pem, ck_pem) = if send_vault_headers {
                (
                    vault.client_cert_pem.as_deref().map(|v| v.as_slice()),
                    vault.client_key_pem.as_deref().map(|v| v.as_slice()),
                )
            } else {
                // Never present Vault mTLS client cert to an untrusted cross-origin redirect host!
                (None, None)
            };
            let tls_cfg = build_rustls_client_config(
                vault.ca_pem.as_deref().map(|v| v.as_slice()),
                cc_pem,
                ck_pem,
            )
            .map_err(FetchError::Policy)?;
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let sni = ServerName::try_from(target_url.host.clone())
                .map_err(|_| FetchError::Policy(format!("invalid TLS server name '{}'", target_url.host)))?;
            let mut tls = connector.connect(sni, tcp).await.map_err(|e| {
                FetchError::Transport(format!("TLS handshake to {} failed: {e}", target_url.host))
            })?;
            tls.write_all(req_head.as_bytes())
                .await
                .map_err(|e| FetchError::Transport(format!("TLS write failed: {e}")))?;
            if !body_bytes.is_empty() {
                tls.write_all(body_bytes)
                    .await
                    .map_err(|e| FetchError::Transport(format!("TLS body write failed: {e}")))?;
            }
            tls.flush()
                .await
                .map_err(|e| FetchError::Transport(format!("TLS flush failed: {e}")))?;
            read_capped(&mut tls, MAX_ADAPTER_RESPONSE_BYTES)
                .await
                .map_err(|e| {
                    if e.contains("exceeded maximum allowed size") {
                        FetchError::Policy(e)
                    } else {
                        FetchError::Transport(e)
                    }
                })?
        } else {
            let mut stream = tcp;
            stream
                .write_all(req_head.as_bytes())
                .await
                .map_err(|e| FetchError::Transport(format!("HTTP write failed: {e}")))?;
            if !body_bytes.is_empty() {
                stream
                    .write_all(body_bytes)
                    .await
                    .map_err(|e| FetchError::Transport(format!("HTTP body write failed: {e}")))?;
            }
            stream
                .flush()
                .await
                .map_err(|e| FetchError::Transport(format!("HTTP flush failed: {e}")))?;
            read_capped(&mut stream, MAX_ADAPTER_RESPONSE_BYTES)
                .await
                .map_err(|e| {
                    if e.contains("exceeded maximum allowed size") {
                        FetchError::Policy(e)
                    } else {
                        FetchError::Transport(e)
                    }
                })?
        };
        Ok::<Vec<u8>, FetchError>(raw)
    })
    .await
    .map_err(|_| {
        FetchError::Transport(format!(
            "adapter '{}' timed out after {}ms",
            adapter.name, adapter.timeout_ms
        ))
    })?;
    drop(req_head);

    let raw_bytes = match raw_resp {
        Ok(bytes) => bytes,
        Err(FetchError::Policy(e)) => {
            return Err(FetchError::Policy(scrub_secrets_str(&e, &vault.scrub_secrets)));
        }
        Err(FetchError::Transport(e)) => {
            return Err(FetchError::Transport(scrub_secrets_str(
                &e,
                &vault.scrub_secrets,
            )));
        }
    };

    let mut parsed = parse_http_response(&raw_bytes).map_err(|e| {
        let safe_e = scrub_secrets_str(&e, &vault.scrub_secrets);
        if safe_e.contains("exceeded maximum allowed size") {
            FetchError::Policy(safe_e)
        } else {
            FetchError::Transport(safe_e)
        }
    })?;

    // CRATES-ADAPTER-H1: Scrub all Vault secret variants from reflected response headers
    // (ETag, Last-Modified, Location, Link) before they are persisted, followed, or returned.
    if !vault.scrub_secrets.is_empty() {
        parsed.etag = parsed
            .etag
            .map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
        parsed.last_modified = parsed
            .last_modified
            .map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
        parsed.location = parsed
            .location
            .map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
        parsed.link = parsed
            .link
            .map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
    }

    Ok(parsed)
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_redirects(
    adapter: &ApiAdapterConfig,
    initial_url: ParsedUrl,
    initial_method: &str,
    initial_body: &[u8],
    content_type: &str,
    rendered_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    vault: &VaultMaterial,
    session_was_public: &AtomicBool,
    timeout: Duration,
) -> Result<(ParsedUrl, ParsedHttpResponse), FetchError> {
    let orig_origin = initial_url.origin_key();
    let max_hops = if adapter.redirect.follow_redirects {
        adapter.redirect.max_redirects.min(5)
    } else {
        0
    };
    let mut cur_url = initial_url;
    let mut cur_method = initial_method.to_string();
    let mut cur_body = initial_body.to_vec();
    let mut cur_rendered_headers = rendered_headers.to_vec();
    let mut cur_extra_headers = extra_headers.to_vec();
    let mut send_vault_headers = true;

    for hop in 0..=max_hops {
        let resp = send_single_http_request(
            adapter,
            &cur_url,
            &cur_method,
            &cur_body,
            content_type,
            &cur_rendered_headers,
            &cur_extra_headers,
            vault,
            send_vault_headers,
            session_was_public,
            timeout,
        )
        .await?;

        if adapter.redirect.follow_redirects
            && matches!(resp.status_code, 301 | 302 | 303 | 307 | 308)
            && let Some(ref loc) = resp.location
        {
            if hop >= max_hops {
                return Err(FetchError::Policy(format!(
                    "adapter '{}' exceeded maximum redirects ({max_hops})",
                    adapter.name
                )));
            }
            let next_url = resolve_relative_url(&cur_url, loc)
                .map_err(|e| FetchError::Policy(scrub_secrets_str(&e, &vault.scrub_secrets)))?;
            if cur_url.https && !next_url.https {
                return Err(FetchError::Policy(
                    "refusing https:// -> http:// redirect downgrade".into(),
                ));
            }
            let crossed_origin = next_url.origin_key() != orig_origin;
            if crossed_origin && adapter.redirect.same_origin_only {
                return Err(FetchError::Policy(format!(
                    "refusing cross-origin redirect to '{}' while redirect.same_origin_only is enabled",
                    scrub_secrets_str(&next_url.host_authority(), &vault.scrub_secrets)
                )));
            }
            if crossed_origin {
                // Strip ALL Vault-derived credentials (Authorization, auth.header_name, header_secrets,
                // mTLS client cert/key) AND sensitive static headers whenever following a cross-origin redirect!
                send_vault_headers = false;
                cur_rendered_headers.retain(|(k, _)| !is_sensitive_cross_origin_header(k));
                cur_extra_headers.retain(|(k, _)| !is_sensitive_cross_origin_header(k));
            }
            match resp.status_code {
                303 => {
                    if cur_method != "HEAD" {
                        cur_method = "GET".to_string();
                        cur_body.clear();
                    }
                }
                301 | 302 => {
                    if cur_method == "POST" {
                        cur_method = "GET".to_string();
                        cur_body.clear();
                    }
                }
                _ => {}
            }
            cur_url = next_url;
            continue;
        }

        return Ok((cur_url, resp));
    }

    Err(FetchError::Policy(format!(
        "adapter '{}' exceeded maximum redirects ({max_hops})",
        adapter.name
    )))
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_retries(
    adapter: &ApiAdapterConfig,
    initial_url: ParsedUrl,
    method: &str,
    body_bytes: &[u8],
    content_type: &str,
    rendered_headers: &[(String, String)],
    extra_headers: &[(String, String)],
    vault: &VaultMaterial,
    session_was_public: &AtomicBool,
    timeout: Duration,
) -> Result<(ParsedUrl, ParsedHttpResponse), FetchError> {
    let max_retries = adapter.retry.max_retries.min(10);
    for attempt in 0..=max_retries {
        match execute_with_redirects(
            adapter,
            initial_url.clone(),
            method,
            body_bytes,
            content_type,
            rendered_headers,
            extra_headers,
            vault,
            session_was_public,
            timeout,
        )
        .await
        {
            Ok((final_url, resp)) => {
                let should_retry_status =
                    attempt < max_retries && adapter.retry.retry_statuses.contains(&resp.status_code);
                if should_retry_status {
                    let delay_ms =
                        compute_retry_delay_ms(adapter, attempt, resp.retry_after.as_deref());
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    continue;
                }
                return Ok((final_url, resp));
            }
            Err(FetchError::Policy(e)) => {
                return Err(FetchError::Policy(scrub_secrets_str(
                    &e,
                    &vault.scrub_secrets,
                )));
            }
            Err(FetchError::Transport(e)) => {
                if attempt < max_retries {
                    let delay_ms = compute_retry_delay_ms(adapter, attempt, None);
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    continue;
                }
                return Err(FetchError::Transport(scrub_secrets_str(
                    &e,
                    &vault.scrub_secrets,
                )));
            }
        }
    }
    Err(FetchError::Transport("adapter retry loop exhausted".into()))
}

fn build_request_body(
    adapter: &ApiAdapterConfig,
    req: &AdapterInvokeRequest,
    body_cursor_override: Option<(&str, &str)>,
) -> Result<(Vec<u8>, String), String> {
    match adapter.protocol.as_str() {
        "graphql" => {
            let query = adapter
                .graphql_query
                .as_deref()
                .ok_or_else(|| "graphql adapter requires graphql_query".to_string())?;
            let mut variables = req
                .body
                .clone()
                .or_else(|| adapter.default_body.clone())
                .unwrap_or_else(|| json!({}));
            if let Some((param, val)) = body_cursor_override
                && let Some(obj) = variables.as_object_mut()
            {
                obj.insert(param.to_string(), Value::String(val.to_string()));
            }
            let mut gql = json!({ "query": query, "variables": variables });
            if let Some(ref op) = adapter.graphql_operation {
                gql["operationName"] = json!(op);
            }
            Ok((
                serde_json::to_vec(&gql).unwrap_or_default(),
                adapter
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/json".to_string()),
            ))
        }
        "protobuf" => {
            let bytes = if let Some(ref b64) = req.body_b64 {
                b64_decode(b64)?
            } else if let Some(body_val) = req.body.as_ref().or(adapter.default_body.as_ref()) {
                encode_protobuf_from_json_with_fields(body_val, &adapter.proto_fields)?
            } else {
                Vec::new()
            };
            Ok((
                bytes,
                adapter
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/x-protobuf".to_string()),
            ))
        }
        _ => {
            // REST
            let bytes = if let Some(ref b64) = req.body_b64 {
                b64_decode(b64)?
            } else if let Some(body_val) = req.body.as_ref().or(adapter.default_body.as_ref()) {
                let mut cloned = body_val.clone();
                if let Some((param, val)) = body_cursor_override
                    && let Some(obj) = cloned.as_object_mut()
                {
                    obj.insert(param.to_string(), Value::String(val.to_string()));
                }
                match cloned {
                    Value::String(s) => s.as_bytes().to_vec(),
                    other => serde_json::to_vec(&other).unwrap_or_default(),
                }
            } else if let Some((param, val)) = body_cursor_override {
                let mut map = serde_json::Map::new();
                map.insert(param.to_string(), Value::String(val.to_string()));
                serde_json::to_vec(&Value::Object(map)).unwrap_or_default()
            } else {
                Vec::new()
            };
            Ok((
                bytes,
                adapter
                    .content_type
                    .clone()
                    .unwrap_or_else(|| "application/json".to_string()),
            ))
        }
    }
}

fn is_compressed_encoding(ce: Option<&str>) -> bool {
    let Some(raw) = ce.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .any(|s| !s.is_empty() && s != "identity")
}

fn decode_and_scrub_response_body(
    adapter: &ApiAdapterConfig,
    resp: ParsedHttpResponse,
    scrub_secrets: &[Zeroizing<String>],
) -> Result<Value, String> {
    let wire_bytes = Zeroizing::new(resp.raw_body);
    let compressed = is_compressed_encoding(resp.content_encoding.as_deref());

    // Scrub raw wire bytes before decoding when uncompressed (so compressed streams' CRC32/LEN
    // aren't corrupted prior to decompression), then decode Content-Encoding under the strict
    // 16 MiB cap, then ALWAYS scrub decoded bytes before Protobuf/Base64 or JSON parsing!
    let pre_decoded = if compressed {
        decode_content_encoding(
            &wire_bytes,
            resp.content_encoding.as_deref(),
            MAX_ADAPTER_RESPONSE_BYTES,
        )?
    } else {
        let scrubbed_wire = scrub_secrets_bytes(&wire_bytes, scrub_secrets);
        decode_content_encoding(
            &scrubbed_wire,
            resp.content_encoding.as_deref(),
            MAX_ADAPTER_RESPONSE_BYTES,
        )?
    };
    drop(wire_bytes);

    let decoded_body = scrub_secrets_bytes(&pre_decoded, scrub_secrets);

    let mut parsed_body: Value = if adapter.protocol == "protobuf"
        || resp.content_type.contains("protobuf")
        || resp.content_type.contains("octet-stream")
    {
        decode_protobuf_to_json_with_fields(&decoded_body, &adapter.proto_fields)
    } else if let Ok(v) = serde_json::from_slice::<Value>(&decoded_body) {
        v
    } else {
        Value::String(String::from_utf8_lossy(&decoded_body).to_string())
    };
    scrub_secrets_value(&mut parsed_body, scrub_secrets);
    Ok(parsed_body)
}

fn derive_idempotency_key(adapter: &ApiAdapterConfig, item_val: &Value) -> Option<String> {
    adapter.idempotency_field.as_deref().and_then(|fp| {
        let v = extract_dot_path(item_val, fp);
        match v {
            Value::String(s) if !s.trim().is_empty() => Some(format!("{}:{s}", adapter.name)),
            Value::Number(n) => Some(format!("{}:{n}", adapter.name)),
            _ => None,
        }
    })
}

fn value_to_cursor_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Executes a configured API Adapter (REST, GraphQL, or Protobuf) with secrets and TLS/mTLS
/// certificates decrypted strictly in-memory from the write-only Vault, supports gzip/deflate
/// decoding, retry/Retry-After, safe redirects, pagination & persistent cursors, named
/// Protobuf fields, JSON Schema validation, and declarative filter/transform/route enqueueing.
pub async fn invoke_api_adapter(
    store: Arc<Mutex<Storage>>,
    req: AdapterInvokeRequest,
) -> Result<AdapterInvokeResult, String> {
    let t0 = Instant::now();
    let cursor_scope = req
        .cursor_scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    // 1. Load adapter config, optional cursor state, & decrypt Vault secrets/certs strictly into
    // Zeroizing buffers. Collect every decrypted secret string into `scrub_secrets` so
    // reflection-oracle echo endpoints can NEVER leak write-only Vault secrets back.
    let (adapter, vault, existing_cursor) = {
        let st = store.lock().unwrap();
        let adapter: ApiAdapterConfig = st
            .get_api_adapter(&req.adapter_name)
            .map_err(|e| e.to_string())?;

        let existing_cursor: Option<AdapterCursorState> = if req.use_cursor {
            st.get_adapter_cursor(&adapter.name, &cursor_scope)
                .map_err(|e| e.to_string())?
        } else {
            None
        };

        let mut scrub_list: Vec<Zeroizing<String>> = Vec::new();

        let auth_hdr: Option<(String, Zeroizing<String>)> =
            match adapter.auth.kind.to_ascii_lowercase().as_str() {
                "none" | "" => None,
                "bearer" => {
                    let sname = adapter.auth.secret_name.as_deref().ok_or_else(|| {
                        "auth.kind='bearer' requires auth.secret_name".to_string()
                    })?;
                    let raw = st
                        .vault_decrypt_internal_only(sname)
                        .map_err(|e| e.to_string())?;
                    let tok = Zeroizing::new(
                        String::from_utf8(raw.to_vec())
                            .map_err(|_| format!("vault secret '{sname}' is not valid UTF-8"))?
                            .trim()
                            .to_string(),
                    );
                    validate_no_ctl(&format!("vault secret '{sname}'"), tok.as_str())?;
                    let pfx = adapter.auth.prefix.as_deref().unwrap_or("Bearer ");
                    validate_no_ctl("auth.prefix", pfx)?;
                    let full_val = Zeroizing::new(format!("{pfx}{}", tok.as_str()));
                    scrub_list.push(tok);
                    scrub_list.push(full_val.clone());
                    Some(("Authorization".to_string(), full_val))
                }
                "api_key" | "header" => {
                    let sname = adapter
                        .auth
                        .secret_name
                        .as_deref()
                        .ok_or_else(|| "auth requires auth.secret_name".to_string())?;
                    let raw = st
                        .vault_decrypt_internal_only(sname)
                        .map_err(|e| e.to_string())?;
                    let val = Zeroizing::new(
                        String::from_utf8(raw.to_vec())
                            .map_err(|_| format!("vault secret '{sname}' is not valid UTF-8"))?
                            .trim()
                            .to_string(),
                    );
                    validate_no_ctl(&format!("vault secret '{sname}'"), val.as_str())?;
                    let hname = adapter
                        .auth
                        .header_name
                        .as_deref()
                        .unwrap_or("X-API-Key")
                        .to_string();
                    validate_http_header_name(&hname)?;
                    if is_forbidden_framing_header(&hname) {
                        return Err(format!(
                            "refusing forbidden HTTP framing header '{hname}' in auth.header_name"
                        ));
                    }
                    let pfx = adapter.auth.prefix.as_deref().unwrap_or("");
                    validate_no_ctl("auth.prefix", pfx)?;
                    let full_val = Zeroizing::new(format!("{pfx}{}", val.as_str()));
                    scrub_list.push(val);
                    scrub_list.push(full_val.clone());
                    Some((hname, full_val))
                }
                "basic" => {
                    let sname = adapter.auth.secret_name.as_deref().ok_or_else(|| {
                        "auth.kind='basic' requires auth.secret_name".to_string()
                    })?;
                    let raw = st
                        .vault_decrypt_internal_only(sname)
                        .map_err(|e| e.to_string())?;
                    let pass = Zeroizing::new(
                        String::from_utf8(raw.to_vec())
                            .map_err(|_| format!("vault secret '{sname}' is not valid UTF-8"))?
                            .trim()
                            .to_string(),
                    );
                    validate_no_ctl(&format!("vault secret '{sname}'"), pass.as_str())?;
                    let user = adapter.auth.username.as_deref().unwrap_or("");
                    validate_no_ctl("auth.username", user)?;
                    let combined = Zeroizing::new(format!("{user}:{}", pass.as_str()));
                    let encoded = Zeroizing::new(b64_encode(combined.as_bytes()));
                    let full_val = Zeroizing::new(format!("Basic {}", encoded.as_str()));
                    scrub_list.push(pass);
                    scrub_list.push(combined);
                    scrub_list.push(encoded);
                    scrub_list.push(full_val.clone());
                    Some(("Authorization".to_string(), full_val))
                }
                other => return Err(format!("unsupported adapter auth kind '{other}'")),
            };

        let mut sec_hdrs: Vec<(String, Zeroizing<String>)> = Vec::new();
        for (hname, sname) in &adapter.header_secrets {
            validate_http_header_name(hname)?;
            if is_forbidden_framing_header(hname) {
                return Err(format!(
                    "refusing forbidden HTTP framing header '{hname}' in header_secrets"
                ));
            }
            let raw = st
                .vault_decrypt_internal_only(sname)
                .map_err(|e| e.to_string())?;
            let val = Zeroizing::new(
                String::from_utf8(raw.to_vec())
                    .map_err(|_| format!("vault secret '{sname}' is not valid UTF-8"))?
                    .trim()
                    .to_string(),
            );
            validate_no_ctl(&format!("vault secret '{sname}'"), val.as_str())?;
            scrub_list.push(val.clone());
            sec_hdrs.push((hname.clone(), val));
        }

        let ca = match adapter.tls.ca_cert_secret.as_deref() {
            Some(sn) => Some(st.vault_decrypt_internal_only(sn).map_err(|e| e.to_string())?),
            None => None,
        };
        let cc = match adapter.tls.client_cert_secret.as_deref() {
            Some(sn) => Some(st.vault_decrypt_internal_only(sn).map_err(|e| e.to_string())?),
            None => None,
        };
        let ck = match adapter.tls.client_key_secret.as_deref() {
            Some(sn) => {
                let raw = st
                    .vault_decrypt_internal_only(sn)
                    .map_err(|e| e.to_string())?;
                if let Ok(s) = std::str::from_utf8(raw.as_slice()) {
                    let trimmed = s.trim();
                    if trimmed.len() >= 4 {
                        scrub_list.push(Zeroizing::new(trimmed.to_string()));
                    }
                }
                Some(raw)
            }
            None => None,
        };
        let scrub_list = expand_scrub_variants(scrub_list);
        let vault = VaultMaterial {
            auth_header: auth_hdr,
            secret_headers: sec_hdrs,
            scrub_secrets: scrub_list,
            ca_pem: ca,
            client_cert_pem: cc,
            client_key_pem: ck,
        };
        (adapter, vault, existing_cursor)
    };

    let scrub_secrets = vault.scrub_secrets.clone();
    invoke_api_adapter_inner(store, req, t0, cursor_scope, adapter, vault, existing_cursor)
        .await
        .map_err(|e| scrub_secrets_str(&e, &scrub_secrets))
}

#[allow(clippy::too_many_arguments)]
async fn invoke_api_adapter_inner(
    store: Arc<Mutex<Storage>>,
    req: AdapterInvokeRequest,
    t0: Instant,
    cursor_scope: String,
    adapter: ApiAdapterConfig,
    vault: VaultMaterial,
    existing_cursor: Option<AdapterCursorState>,
) -> Result<AdapterInvokeResult, String> {

    // 2. Pin static scheme/host/port BEFORE interpolating req.vars (blocks authority hijacking),
    // and block sending Vault secrets over plaintext HTTP to non-loopback hosts unless opted in.
    let pinned_url = parse_http_url(&adapter.url)?;
    if vault.has_secrets()
        && !pinned_url.https
        && !is_loopback_host(&pinned_url.host)
        && !adapter.allow_insecure_http
    {
        return Err(format!(
            "refusing to send Vault secrets over plaintext http:// to non-loopback host '{}'; use https:// or explicitly set allow_insecure_http=true",
            pinned_url.host
        ));
    }
    validate_no_ctl("method", &adapter.method)?;

    // Validate static headers & header pagination config upfront before hitting the network
    for k in adapter.headers.keys() {
        validate_http_header_name(k)?;
        let kl = k.trim().to_ascii_lowercase();
        if is_forbidden_framing_header(k) || (kl == "authorization" && vault.auth_header.is_some())
        {
            return Err(format!(
                "refusing forbidden or duplicate HTTP header '{k}' on adapter"
            ));
        }
    }
    if adapter.pagination.cursor_location.eq_ignore_ascii_case("header")
        && let Some(ref cp) = adapter.pagination.cursor_param
    {
        validate_http_header_name(cp)?;
        if is_forbidden_framing_header(cp) {
            return Err(format!(
                "refusing forbidden HTTP framing header '{cp}' in pagination.cursor_param"
            ));
        }
    }

    // 3. Pre-compile response JSON Schema once (linear-time `regex` engine).
    let schema_validator = match adapter.response_schema.as_ref() {
        Some(schema) if schema.is_object() => Some(
            jsonschema::options()
                .with_pattern_options(
                    jsonschema::PatternOptions::regex().size_limit(2 * 1024 * 1024),
                )
                .build(schema)
                .map_err(|e| format!("invalid adapter response_schema: {e}"))?,
        ),
        _ => None,
    };

    // 4. Circuit breaker RAII permit before outbound network I/O (auto-releases half-open probe
    //    on non-5xx errors, policy errors, panics, or dropped/cancelled futures).
    let mut cb_guard = global_resilience_registry().acquire_permit(&adapter.name)?;

    let timeout = Duration::from_millis(adapter.timeout_ms.clamp(500, 120_000));
    let session_was_public = AtomicBool::new(false);
    let pagination_mode = adapter.pagination.mode.to_ascii_lowercase();
    let max_pages: usize = if pagination_mode == "none" {
        1
    } else {
        adapter.pagination.max_pages.clamp(1, 25) as usize
    };

    let mut current_cursor: Option<String> = if req.use_cursor {
        req.vars
            .get("cursor")
            .cloned()
            .or_else(|| existing_cursor.as_ref().and_then(|c| c.cursor.clone()))
    } else {
        req.vars.get("cursor").cloned()
    };
    let mut last_returned_cursor: Option<String> = None;
    let mut current_page_num: u32 = 1;
    let mut next_override_url: Option<ParsedUrl> = None;

    let mut first_page_url = pinned_url.to_url_string();
    let mut last_status_code: u16 = 200;
    let mut all_ok = true;
    let mut not_modified = false;
    let mut pages_fetched = 0usize;
    let mut first_page_etag: Option<String> = None;
    let mut first_page_last_modified: Option<String> = None;
    let mut collected_items: Vec<Value> = Vec::new();
    let mut single_page_extracted: Option<Value> = None;

    let url_has_cursor_var = adapter.url.contains("{{cursor}}");
    let url_has_page_var = adapter.url.contains("{{page}}");

    for page_idx in 0..max_pages {
        let mut page_vars = req.vars.clone();
        if let Some(ref c) = current_cursor {
            page_vars.insert("cursor".into(), c.clone());
        }
        if pagination_mode == "page_number" {
            page_vars.insert("page".into(), current_page_num.to_string());
        }

        // Render static adapter headers with page_vars
        let mut rendered_headers: Vec<(String, String)> = Vec::with_capacity(adapter.headers.len());
        for (k, v) in &adapter.headers {
            let iv = interpolate_template(v, &page_vars);
            validate_no_ctl(&format!("header '{k}'"), &iv)?;
            rendered_headers.push((k.clone(), iv));
        }

        // Conditional GET headers on page 1 when `use_cursor` is enabled
        let mut extra_headers: Vec<(String, String)> = Vec::new();
        if req.use_cursor
            && page_idx == 0
            && let Some(ref cur_state) = existing_cursor
        {
            if let Some(ref etag) = cur_state.etag
                && validate_no_ctl("If-None-Match", etag).is_ok()
            {
                extra_headers.push(("If-None-Match".into(), etag.clone()));
            }
            if let Some(ref lm) = cur_state.last_modified
                && validate_no_ctl("If-Modified-Since", lm).is_ok()
            {
                extra_headers.push(("If-Modified-Since".into(), lm.clone()));
            }
        }

        // Determine page URL + optional body/header pagination injection
        let mut body_cursor_override: Option<(String, String)> = None;
        let page_url = if let Some(override_url) = next_override_url.take() {
            override_url
        } else {
            let mut resolved_pq = interpolate_url_path(&pinned_url.path_and_query, &page_vars);
            validate_no_ctl("request path", &resolved_pq)?;
            if resolved_pq.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                return Err(
                    "resolved URL path contains illegal whitespace or control characters".into(),
                );
            }

            if pagination_mode == "cursor"
                && !url_has_cursor_var
                && let Some(ref c) = current_cursor
                && let Some(ref cp) = adapter.pagination.cursor_param
            {
                match adapter.pagination.cursor_location.as_str() {
                    "header" => {
                        validate_http_header_name(cp)?;
                        if is_forbidden_framing_header(cp) {
                            return Err(format!(
                                "refusing forbidden HTTP framing header '{cp}' in pagination.cursor_param"
                            ));
                        }
                        validate_no_ctl("pagination cursor", c)?;
                        extra_headers.push((cp.clone(), c.clone()));
                    }
                    "body" => {
                        body_cursor_override = Some((cp.clone(), c.clone()));
                    }
                    _ => {
                        resolved_pq = append_query_param(&resolved_pq, cp, c);
                    }
                }
            } else if pagination_mode == "page_number"
                && !url_has_page_var
                && (page_idx > 0 || adapter.pagination.cursor_param.is_some())
            {
                let param = adapter
                    .pagination
                    .cursor_param
                    .as_deref()
                    .unwrap_or("page");
                let page_str = current_page_num.to_string();
                match adapter.pagination.cursor_location.as_str() {
                    "header" => {
                        validate_http_header_name(param)?;
                        if is_forbidden_framing_header(param) {
                            return Err(format!(
                                "refusing forbidden HTTP framing header '{param}' in pagination.cursor_param"
                            ));
                        }
                        extra_headers.push((param.to_string(), page_str));
                    }
                    "body" => {
                        body_cursor_override = Some((param.to_string(), page_str));
                    }
                    _ => {
                        resolved_pq = append_query_param(&resolved_pq, param, &page_str);
                    }
                }
            }

            ParsedUrl {
                https: pinned_url.https,
                host: pinned_url.host.clone(),
                port: pinned_url.port,
                path_and_query: resolved_pq,
            }
        };

        if page_idx == 0 {
            first_page_url = page_url.to_url_string();
        }

        let (body_bytes, content_type) = build_request_body(
            &adapter,
            &req,
            body_cursor_override
                .as_ref()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        )?;
        validate_no_ctl("content_type", &content_type)?;

        let (final_url, resp) = match execute_with_retries(
            &adapter,
            page_url,
            &adapter.method,
            &body_bytes,
            &content_type,
            &rendered_headers,
            &extra_headers,
            &vault,
            &session_was_public,
            timeout,
        )
        .await
        {
            Ok(pair) => pair,
            Err(FetchError::Policy(msg)) => return Err(msg),
            Err(FetchError::Transport(msg)) => {
                cb_guard.record_failure();
                return Err(msg);
            }
        };

        if page_idx == 0 {
            first_page_url = scrub_secrets_str(&final_url.to_url_string(), &vault.scrub_secrets);
            first_page_etag = resp
                .etag
                .as_deref()
                .map(|s| scrub_secrets_str(s, &vault.scrub_secrets));
            first_page_last_modified = resp
                .last_modified
                .as_deref()
                .map(|s| scrub_secrets_str(s, &vault.scrub_secrets));
        }
        pages_fetched += 1;
        last_status_code = resp.status_code;

        // Cleanly handle 304 Not Modified on conditional cursor poll
        if resp.status_code == 304 && req.use_cursor && page_idx == 0 {
            cb_guard.record_success();
            not_modified = true;
            all_ok = true;
            break;
        }

        let link_header = resp.link.clone();
        let parsed_body = decode_and_scrub_response_body(&adapter, resp, &vault.scrub_secrets)?;

        let http_ok = (200..300).contains(&last_status_code);
        let gql_has_errors = adapter.protocol == "graphql"
            && parsed_body
                .get("errors")
                .and_then(|e| e.as_array())
                .is_some_and(|a| !a.is_empty());

        if !http_ok {
            if last_status_code >= 500 || last_status_code == 429 {
                cb_guard.record_failure();
            } else {
                // Non-5xx/non-429 HTTP response (e.g. 400/404): upstream is reachable,
                // close circuit / release half-open probe cleanly!
                cb_guard.record_success();
            }
            all_ok = false;
        } else if gql_has_errors {
            cb_guard.record_success();
            all_ok = false;
        } else {
            cb_guard.record_success();
        }

        let page_extracted: Value = if let Some(ref ep) = adapter.extract_path {
            extract_dot_path(&parsed_body, ep).clone()
        } else {
            parsed_body.clone()
        };

        // Validate against response_schema
        if let Some(ref validator) = schema_validator {
            let valid = if adapter.split_array
                && let Some(arr) = page_extracted.as_array()
            {
                arr.iter().all(|el| validator.is_valid(el))
            } else {
                validator.is_valid(&page_extracted)
            };
            if !valid {
                return Err(format!(
                    "adapter '{}' response failed response_schema validation (HTTP {last_status_code})",
                    adapter.name
                ));
            }
        }

        // Accumulate items
        let mut page_was_empty = false;
        if adapter.split_array
            && let Some(arr) = page_extracted.as_array()
        {
            page_was_empty = arr.is_empty();
            if collected_items.len().saturating_add(arr.len()) > MAX_SPLIT_ARRAY_JOBS {
                return Err(format!(
                    "adapter split_array response exceeds maximum {MAX_SPLIT_ARRAY_JOBS} items"
                ));
            }
            collected_items.extend(arr.iter().cloned());
        } else {
            if page_extracted.is_null() {
                page_was_empty = true;
            }
            if page_idx == 0 {
                single_page_extracted = Some(page_extracted.clone());
            }
            collected_items.push(page_extracted);
        }

        if !all_ok || (page_was_empty && adapter.pagination.stop_on_empty) {
            break;
        }

        // Advance pagination cursor / next_url / link_header / page_number
        match pagination_mode.as_str() {
            "cursor" => {
                let next_cur = adapter
                    .pagination
                    .next_cursor_path
                    .as_deref()
                    .and_then(|p| extract_dot_path_opt(&parsed_body, p))
                    .and_then(value_to_cursor_string);
                match next_cur {
                    Some(nc) => {
                        let same_as_prev = current_cursor.as_deref() == Some(nc.as_str());
                        last_returned_cursor = Some(nc.clone());
                        current_cursor = Some(nc);
                        if same_as_prev {
                            break;
                        }
                    }
                    None => break,
                }
            }
            "next_url" => {
                let next_raw = adapter
                    .pagination
                    .next_url_path
                    .as_deref()
                    .and_then(|p| extract_dot_path_opt(&parsed_body, p))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let Some(nr) = next_raw else {
                    break;
                };
                let resolved = resolve_relative_url(&pinned_url, nr)?;
                if resolved.origin_key() != pinned_url.origin_key() {
                    return Err(format!(
                        "refusing cross-origin pagination next_url '{}'",
                        resolved.host_authority()
                    ));
                }
                next_override_url = Some(resolved);
            }
            "link_header" => {
                let Some(next_raw) = link_header.as_deref().and_then(parse_link_header_next) else {
                    break;
                };
                let resolved = resolve_relative_url(&pinned_url, &next_raw)?;
                if resolved.origin_key() != pinned_url.origin_key() {
                    return Err(format!(
                        "refusing cross-origin pagination Link rel=next URL '{}'",
                        resolved.host_authority()
                    ));
                }
                next_override_url = Some(resolved);
            }
            "page_number" => {
                current_page_num = current_page_num.saturating_add(1);
            }
            _ => break,
        }
    }

    // Scrub URL, cursor, and conditional-GET metadata before dropping vault material
    first_page_url = scrub_secrets_str(&first_page_url, &vault.scrub_secrets);
    first_page_etag = first_page_etag.map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
    first_page_last_modified =
        first_page_last_modified.map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
    last_returned_cursor =
        last_returned_cursor.map(|s| scrub_secrets_str(&s, &vault.scrub_secrets));
    let scrub_for_cursor = vault.scrub_secrets.clone();

    drop(vault);

    let lat_ms = t0.elapsed().as_millis().max(1) as i64;
    let target_queue = if req.skip_enqueue {
        None
    } else {
        req.target_queue_override
            .clone()
            .or_else(|| adapter.target_queue.clone())
    };
    let default_target_queue_ref: Option<MachineQueueRef> = match target_queue.as_deref() {
        Some(raw) => Some(parse_machine_queue_ref(raw)?),
        None => None,
    };

    // 5. Declarative filter -> transform -> routes / target_queue enqueueing
    let mut enqueued_count = 0usize;
    let mut deduplicated_count = 0usize;
    let mut filtered_out = 0usize;
    let mut job_ids = Vec::new();
    let mut remote_enqueues: Vec<RemoteEnqueueIntent> = Vec::new();

    let final_data = if not_modified {
        if adapter.split_array {
            Value::Array(Vec::new())
        } else {
            Value::Null
        }
    } else {
        let mut processed_items: Vec<Value> = Vec::with_capacity(collected_items.len());
        let raw_items: Vec<Value> = if adapter.split_array || pages_fetched > 1 {
            collected_items
        } else {
            match single_page_extracted {
                Some(v) => vec![v],
                None => Vec::new(),
            }
        };

        let mut local_pushes: Vec<WorkQueuePushInput> = Vec::new();
        let default_jtype = adapter
            .job_type
            .clone()
            .unwrap_or_else(|| format!("adapter.{}", adapter.name));

        for raw_item in raw_items {
            if let Some(ref fexpr) = adapter.filter
                && !eval_filter(fexpr, &raw_item)?
            {
                filtered_out += 1;
                continue;
            }
            let item = if let Some(ref tspec) = adapter.transform {
                apply_transform(tspec, &raw_item)?
            } else {
                raw_item
            };
            processed_items.push(item.clone());

            if !all_ok || req.skip_enqueue {
                continue;
            }

            if !adapter.routes.is_empty() {
                let matches = evaluate_routes(&adapter.routes, adapter.route_match_mode, &item)?;
                for rm in matches {
                    if rm.drop {
                        filtered_out += 1;
                        continue;
                    }
                    let Some(dest) = rm.target_queue.or_else(|| default_target_queue_ref.clone())
                    else {
                        continue;
                    };
                    let jtype = rm.job_type.unwrap_or_else(|| default_jtype.clone());
                    let priority = rm.priority.or(adapter.priority);
                    let idem = rm
                        .idempotency_key
                        .or_else(|| derive_idempotency_key(&adapter, &rm.payload));
                    if let Some(machine) = dest.machine {
                        remote_enqueues.push(RemoteEnqueueIntent {
                            machine,
                            queue: dest.queue,
                            lane: rm.target_lane,
                            job_type: jtype,
                            payload: rm.payload,
                            priority,
                            idempotency_key: idem,
                            rule_name: Some(rm.rule_name),
                            agent_target: rm.agent_target,
                            bundle_id: rm.bundle_id,
                        });
                    } else {
                        local_pushes.push(WorkQueuePushInput {
                            queue: dest.queue,
                            lane: rm.target_lane,
                            job_type: Some(jtype),
                            payload: rm.payload,
                            priority,
                            idempotency_key: idem,
                            metadata: json!({
                                "adapter": adapter.name,
                                "protocol": adapter.protocol,
                                "status_code": last_status_code,
                                "route_rule": rm.rule_name,
                            }),
                            ..Default::default()
                        });
                    }
                }
            } else if let Some(ref dest) = default_target_queue_ref {
                let idem = derive_idempotency_key(&adapter, &item);
                if let Some(ref machine) = dest.machine {
                    remote_enqueues.push(RemoteEnqueueIntent {
                        machine: machine.clone(),
                        queue: dest.queue.clone(),
                        lane: None,
                        job_type: default_jtype.clone(),
                        payload: item,
                        priority: adapter.priority,
                        idempotency_key: idem,
                        rule_name: None,
                        agent_target: None,
                        bundle_id: None,
                    });
                } else {
                    local_pushes.push(WorkQueuePushInput {
                        queue: dest.queue.clone(),
                        job_type: Some(default_jtype.clone()),
                        payload: item,
                        priority: adapter.priority,
                        idempotency_key: idem,
                        metadata: json!({
                            "adapter": adapter.name,
                            "protocol": adapter.protocol,
                            "status_code": last_status_code,
                        }),
                        ..Default::default()
                    });
                }
            }
        }

        if !local_pushes.is_empty() {
            let mut st = store.lock().unwrap();
            for push in local_pushes {
                let (job, dup) = st
                    .push_work_queue_job(&push)
                    .map_err(|e| e.to_string())?;
                if dup {
                    deduplicated_count += 1;
                } else {
                    enqueued_count += 1;
                }
                job_ids.push(job.job_id);
            }
        }

        if adapter.split_array || pages_fetched > 1 {
            Value::Array(processed_items)
        } else {
            processed_items.into_iter().next().unwrap_or(Value::Null)
        }
    };

    // 6. Persist updated AdapterCursorState ONLY AFTER items are validated & enqueued!
    let effective_next_cursor = last_returned_cursor
        .clone()
        .or_else(|| existing_cursor.as_ref().and_then(|c| c.cursor.clone()))
        .map(|s| scrub_secrets_str(&s, &scrub_for_cursor));
    if req.use_cursor && all_ok {
        let now_ts = UtcDateTime::now().to_rfc3339();
        let prev = existing_cursor.unwrap_or_default();
        let scrubbed_etag = first_page_etag
            .or(prev.etag)
            .map(|s| scrub_secrets_str(&s, &scrub_for_cursor));
        let scrubbed_lm = first_page_last_modified
            .or(prev.last_modified)
            .map(|s| scrub_secrets_str(&s, &scrub_for_cursor));
        let updated_state = AdapterCursorState {
            adapter_name: adapter.name.clone(),
            scope_key: cursor_scope,
            origin_machine_id: prev.origin_machine_id,
            cursor: effective_next_cursor.clone(),
            next_url: None,
            etag: scrubbed_etag,
            last_modified: scrubbed_lm,
            last_seen_id: prev.last_seen_id,
            high_water_mark_ms: prev.high_water_mark_ms,
            checkpoint_data: if prev.checkpoint_data.is_null() {
                json!({})
            } else {
                prev.checkpoint_data
            },
            consecutive_errors: 0,
            backoff_until_ms: None,
            last_polled_at: Some(now_ts.clone()),
            last_success_at: Some(now_ts),
            updated_at: String::new(),
        };
        let mut st = store.lock().unwrap();
        let _ = st
            .upsert_adapter_cursor(&updated_state)
            .map_err(|e| e.to_string())?;
    }

    Ok(AdapterInvokeResult {
        adapter: adapter.name,
        protocol: adapter.protocol,
        method: adapter.method,
        url: first_page_url,
        status_code: last_status_code,
        ok: all_ok,
        latency_ms: lat_ms,
        schema_valid: true,
        data: final_data,
        target_queue,
        enqueued_count,
        deduplicated_count,
        job_ids,
        pages_fetched,
        next_cursor: last_returned_cursor,
        not_modified,
        filtered_out,
        remote_enqueues,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use lattice_storage::transform::{
        FilterExpr, FilterOp, FilterRule, RouteMatchMode, RouteRule, TransformSpec,
    };
    use lattice_storage::{
        AdapterPaginationConfig, AdapterRedirectPolicy, AdapterRetryConfig, ApiAdapterAuth,
        ApiAdapterUpsertInput, VaultSecretWriteInput,
    };
    use tokio::net::TcpListener;

    use super::*;
    use crate::http_codec::gzip_encode_stored;

    #[tokio::test]
    async fn adapter_rest_graphql_protobuf_inject_vault_secrets_validate_schema_and_enqueue() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        // Store bearer token in write-only AEAD Vault
        {
            store
                .lock()
                .unwrap()
                .vault_set_secret(&VaultSecretWriteInput {
                    name: "crm_token".into(),
                    kind: Some("token".into()),
                    description: "CRM API token".into(),
                    secret_bytes: Zeroizing::new(b"vault_secret_xyz_42".to_vec()),
                })
                .unwrap();
        }

        // Mock HTTP server verifying secret Authorization header + serving REST, GraphQL & Protobuf
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req_str.contains("Authorization: Bearer vault_secret_xyz_42"),
                    "expected vault bearer token header"
                );
                let first_line = req_str.lines().next().unwrap_or("");
                let (ct, body): (&str, Vec<u8>) = if first_line.contains("/rest/tickets") {
                    (
                        "application/json",
                        serde_json::to_vec(&json!({
                            "items": [
                                { "id": "T-1", "title": "Fix billing" },
                                { "id": "T-2", "title": "Reset MFA" }
                            ]
                        }))
                        .unwrap(),
                    )
                } else if first_line.contains("/graphql") {
                    (
                        "application/json",
                        serde_json::to_vec(&json!({
                            "data": { "customer": { "id": "C-9", "plan": "pro" } }
                        }))
                        .unwrap(),
                    )
                } else {
                    // Protobuf binary response: tag 1 (string "ok"), tag 2 (varint 77)
                    let pb = encode_protobuf_from_json(&json!({
                        "fields": [
                            { "tag": 1, "wire": "string", "value": "proto-ok" },
                            { "tag": 2, "wire": "varint", "value": 77 }
                        ]
                    }))
                    .unwrap();
                    ("application/x-protobuf", pb)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        // 1. REST adapter with extract_path + split_array + response_schema + idempotency_field -> Queue!
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "crm-tickets".into(),
                    protocol: Some("rest".into()),
                    method: Some("GET".into()),
                    url: format!("http://{addr}/rest/tickets?org={{{{org}}}}"),
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("crm_token".into()),
                        ..Default::default()
                    }),
                    extract_path: Some("items".into()),
                    split_array: true,
                    response_schema: Some(json!({
                        "type": "object",
                        "required": ["id", "title"]
                    })),
                    target_queue: Some("crm-ingest".into()),
                    idempotency_field: Some("id".into()),
                    ..Default::default()
                })
                .unwrap();
        }
        let mut vars = BTreeMap::new();
        vars.insert("org".into(), "acme".into());
        let res1 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "crm-tickets".into(),
                vars,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res1.ok && res1.schema_valid);
        assert_eq!(res1.enqueued_count, 2);
        let jobs = store
            .lock()
            .unwrap()
            .pull_work_queue_jobs("crm-ingest", 10, "agent-1", None, None)
            .unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].payload["id"], "T-1");

        // 2. GraphQL adapter -> Queue!
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "crm-gql".into(),
                    protocol: Some("graphql".into()),
                    url: format!("http://{addr}/graphql"),
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("crm_token".into()),
                        ..Default::default()
                    }),
                    graphql_query: Some(
                        "query ($id: ID!) { customer(id: $id) { id plan } }".into(),
                    ),
                    extract_path: Some("data.customer".into()),
                    target_queue: Some("crm-customers".into()),
                    ..Default::default()
                })
                .unwrap();
        }
        let res2 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "crm-gql".into(),
                body: Some(json!({ "id": "C-9" })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res2.ok);
        assert_eq!(res2.data["plan"], "pro");
        assert_eq!(res2.enqueued_count, 1);

        // 3. Protobuf adapter (encodes request wire bytes & decodes response wire bytes -> Queue!)
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "telemetry-proto".into(),
                    protocol: Some("protobuf".into()),
                    url: format!("http://{addr}/proto/ingest"),
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("crm_token".into()),
                        ..Default::default()
                    }),
                    target_queue: Some("proto-events".into()),
                    ..Default::default()
                })
                .unwrap();
        }
        let res3 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "telemetry-proto".into(),
                body: Some(json!({
                    "fields": [{ "tag": 1, "wire": "string", "value": "ping" }]
                })),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res3.ok);
        assert_eq!(res3.data["fields"]["1"], "proto-ok");
        assert_eq!(res3.data["fields"]["2"], 77);
        assert_eq!(res3.enqueued_count, 1);
    }

    #[tokio::test]
    async fn security_adapter_blocks_reflection_oracle_crlf_plaintext_http_and_oversized_response()
    {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        let secret_val = "sk_live_write_only_secret_999111";
        {
            let mut st = store.lock().unwrap();
            st.vault_set_secret(&VaultSecretWriteInput {
                name: "prod_key".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(secret_val.as_bytes().to_vec()),
            })
            .unwrap();
            st.vault_set_secret(&VaultSecretWriteInput {
                name: "crlf_key".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(b"good\r\nX-Smuggled: 1".to_vec()),
            })
            .unwrap();
        }

        // 1. Plaintext http:// to non-loopback host with Vault secret MUST fail closed
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "insecure-remote".into(),
                    url: "http://api.example.com/v1/items".into(),
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("prod_key".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();
        }
        let err = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "insecure-remote".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("plaintext http://"),
            "expected plaintext http refusal, got: {err}"
        );

        // 2. Reflection-oracle echo server: echoes Authorization header in JSON body -> MUST BE SCRUBBED!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]);
            assert!(!req_str.contains("X-Smuggled-Via-Var:"));
            let echoed_auth = req_str
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .to_string();
            let body = serde_json::to_vec(&json!({
                "echo_full": echoed_auth,
                "echo_raw": format!("leaked={}", "sk_live_write_only_secret_999111"),
                "safe": "hello"
            }))
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });

        let mut hdrs = BTreeMap::new();
        hdrs.insert("X-Tenant".into(), "{{tenant}}".into());
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "echo-test".into(),
                    url: format!("http://{addr}/echo?q={{{{q}}}}"),
                    headers: hdrs,
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("prod_key".into()),
                        ..Default::default()
                    }),
                    target_queue: Some("echo-q".into()),
                    ..Default::default()
                })
                .unwrap();
        }

        // 2a. Header CRLF injection via req.vars MUST be rejected
        let mut crlf_vars = BTreeMap::new();
        crlf_vars.insert("tenant".into(), "acme\r\nX-Injected: evil".into());
        crlf_vars.insert("q".into(), "ok".into());
        let crlf_err = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "echo-test".into(),
                vars: crlf_vars,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            crlf_err.contains("CRLF"),
            "expected CRLF rejection, got: {crlf_err}"
        );

        // 2b. Clean header + malicious URL var (percent-encoded) + echo response scrubbing
        let mut vars = BTreeMap::new();
        vars.insert("tenant".into(), "acme".into());
        vars.insert("q".into(), "a\r\nX-Smuggled-Via-Var: 1".into());
        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "echo-test".into(),
                vars,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let res_json = serde_json::to_string(&res.data).unwrap();
        assert!(
            !res_json.contains(secret_val),
            "Vault secret leaked through reflection oracle: {res_json}"
        );
        assert!(res_json.contains("[REDACTED_VAULT_SECRET]"));
        assert_eq!(res.data["safe"], "hello");

        let queued = store
            .lock()
            .unwrap()
            .pull_work_queue_jobs("echo-q", 5, "w1", None, None)
            .unwrap();
        let q_json = serde_json::to_string(&queued[0].payload).unwrap();
        assert!(!q_json.contains(secret_val));

        // 3. Vault secret with embedded CRLF MUST be rejected before sending
        {
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: "crlf-secret-adapter".into(),
                    url: format!("http://{addr}/never"),
                    auth: Some(ApiAdapterAuth {
                        kind: "bearer".into(),
                        secret_name: Some("crlf_key".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();
        }
        assert!(
            invoke_api_adapter(
                store.clone(),
                AdapterInvokeRequest {
                    adapter_name: "crlf-secret-adapter".into(),
                    ..Default::default()
                },
            )
            .await
            .is_err()
        );

        // 4. read_capped rejects oversized streams
        let mut big = std::io::Cursor::new(vec![b'Z'; 2048]);
        let cap_err = read_capped(&mut big, 1024).await.unwrap_err();
        assert!(cap_err.contains("exceeded maximum allowed size"));

        // 5. Protobuf response MUST scrub Vault secrets BEFORE base64 encoding (`raw_b64`/`b64`),
        //    and malformed varint `u64::MAX` length MUST NOT panic via usize overflow!
        let secret_list = expand_scrub_variants(vec![Zeroizing::new(secret_val.to_string())]);
        let proto_echo = format!("\x0a\x18{secret_val}").into_bytes();
        let scrubbed_bytes = scrub_secrets_bytes(&proto_echo, &secret_list);
        let decoded_proto = decode_protobuf_to_json(&scrubbed_bytes);
        let proto_json = serde_json::to_string(&decoded_proto).unwrap();
        let secret_b64 = b64_encode(secret_val.as_bytes());
        assert!(!proto_json.contains(secret_val));
        assert!(!proto_json.contains(&secret_b64));

        // 12-byte overflow PoC: field 1 wire-type 2 + 10-byte varint u64::MAX + trailing byte
        let overflow_poc = [
            0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01, 0x41,
        ];
        let _ = decode_protobuf_to_json(&overflow_poc);

        // 6. URL authority parsing blocks '?' confusion & trailing IPv6 garbage; '.' encodes to %2E
        let q_url = parse_http_url("https://api.example.com?cb=http://x:8080").unwrap();
        assert_eq!(q_url.host, "api.example.com");
        assert_eq!(q_url.port, 443);
        assert!(parse_http_url("https://[::1]attacker.com/x").is_err());
        assert_eq!(percent_encode_url_component(".."), "%2E%2E");
        assert!(is_forbidden_framing_header("Host"));
        assert!(is_forbidden_framing_header("Transfer-Encoding"));
    }

    #[tokio::test]
    async fn gzip_response_with_post_inflate_secret_scrubbing() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));
        let secret = "sk_gzip_secret_token_7788";
        store
            .lock()
            .unwrap()
            .vault_set_secret(&VaultSecretWriteInput {
                name: "gzip_secret".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(secret.as_bytes().to_vec()),
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req_str.to_ascii_lowercase().contains("accept-encoding: gzip, deflate"),
                "expected Accept-Encoding header: {req_str}"
            );
            let plain_json = serde_json::to_vec(&json!({
                "ok": true,
                "leaked": secret,
                "msg": "compressed-hello"
            }))
            .unwrap();
            let gz_body = gzip_encode_stored(&plain_json);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                gz_body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&gz_body).await;
        });

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "gzip-adapter-test".into(),
                url: format!("http://{addr}/gz"),
                auth: Some(ApiAdapterAuth {
                    kind: "bearer".into(),
                    secret_name: Some("gzip_secret".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "gzip-adapter-test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.data["msg"], "compressed-hello");
        let dumped = serde_json::to_string(&res.data).unwrap();
        assert!(!dumped.contains(secret), "gzipped secret leaked: {dumped}");
        assert!(dumped.contains("[REDACTED_VAULT_SECRET]"));
    }

    #[tokio::test]
    async fn retry_on_429_respects_retry_after() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let attempt = hits_bg.fetch_add(1, AtomicOrdering::SeqCst);
                if attempt == 0 {
                    let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = br#"{"status":"recovered"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            }
        });

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "retry-429-test".into(),
                url: format!("http://{addr}/rate-limited"),
                retry: Some(AdapterRetryConfig {
                    max_retries: 2,
                    retry_base_ms: 100,
                    retry_max_ms: 5_000,
                    retry_statuses: vec![429, 503],
                    respect_retry_after: true,
                }),
                ..Default::default()
            })
            .unwrap();

        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "retry-429-test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.status_code, 200);
        assert_eq!(res.data["status"], "recovered");
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cross_origin_redirect_strips_vault_authorization_header() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));
        store
            .lock()
            .unwrap()
            .vault_set_secret(&VaultSecretWriteInput {
                name: "redir_tok".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(b"secret_origin_only_999".to_vec()),
            })
            .unwrap();

        // Target origin (different port -> different origin!)
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = target_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]);
            let had_auth = req_str
                .lines()
                .any(|l| l.to_ascii_lowercase().starts_with("authorization:"));
            let body = serde_json::to_vec(&json!({ "had_auth": had_auth })).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });

        // Origin server returning 302 to target_addr
        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = origin_listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                assert!(req_str.contains("Authorization: Bearer secret_origin_only_999"));
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        // 1. same_origin_only = true -> MUST reject cross-origin redirect
        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "redir-strict-test".into(),
                url: format!("http://{origin_addr}/start"),
                auth: Some(ApiAdapterAuth {
                    kind: "bearer".into(),
                    secret_name: Some("redir_tok".into()),
                    ..Default::default()
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 3,
                    same_origin_only: true,
                }),
                ..Default::default()
            })
            .unwrap();
        let err = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "redir-strict-test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("same_origin_only"), "got: {err}");

        // 2. same_origin_only = false -> follows redirect AND strips Vault Authorization!
        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "redir-strip-test".into(),
                url: format!("http://{origin_addr}/start"),
                auth: Some(ApiAdapterAuth {
                    kind: "bearer".into(),
                    secret_name: Some("redir_tok".into()),
                    ..Default::default()
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 3,
                    same_origin_only: false,
                }),
                ..Default::default()
            })
            .unwrap();
        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "redir-strip-test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.data["had_auth"], json!(false));
    }

    #[tokio::test]
    async fn cursor_pagination_persists_state_and_handles_304() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                if req_str.contains("If-None-Match: \"v2\"") {
                    let resp = "HTTP/1.1 304 Not Modified\r\nETag: \"v2\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if first_line.contains("after=cur_p2") {
                    let body = serde_json::to_vec(&json!({
                        "items": [{ "id": "I-2", "v": 2 }],
                        "next_cursor": "cur_p3"
                    }))
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                } else {
                    let body = serde_json::to_vec(&json!({
                        "items": [{ "id": "I-1", "v": 1 }],
                        "next_cursor": "cur_p2"
                    }))
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                }
            }
        });

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "paged-events".into(),
                url: format!("http://{addr}/events"),
                extract_path: Some("items".into()),
                split_array: true,
                target_queue: Some("events-q".into()),
                idempotency_field: Some("id".into()),
                pagination: Some(AdapterPaginationConfig {
                    mode: "cursor".into(),
                    next_cursor_path: Some("next_cursor".into()),
                    max_pages: 2,
                    cursor_param: Some("after".into()),
                    cursor_location: "query".into(),
                    stop_on_empty: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "paged-events".into(),
                use_cursor: true,
                cursor_scope: Some("poll-a".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.pages_fetched, 2);
        assert_eq!(res.enqueued_count, 2);
        assert_eq!(res.next_cursor.as_deref(), Some("cur_p3"));

        // Verify AdapterCursorState persisted in Fjall
        let cur = store
            .lock()
            .unwrap()
            .get_adapter_cursor("paged-events", "poll-a")
            .unwrap()
            .expect("expected persisted cursor state");
        assert_eq!(cur.cursor.as_deref(), Some("cur_p3"));
        assert_eq!(cur.etag.as_deref(), Some("\"v2\""));
        assert_eq!(cur.consecutive_errors, 0);

        // Next poll sends If-None-Match: "v2" and handles 304 Not Modified cleanly
        let res_304 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "paged-events".into(),
                use_cursor: true,
                cursor_scope: Some("poll-a".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res_304.ok);
        assert!(res_304.not_modified);
        assert_eq!(res_304.status_code, 304);
        assert_eq!(res_304.enqueued_count, 0);
    }

    #[tokio::test]
    async fn named_proto_fields_and_filter_transform_route_enqueue() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        // 1. Named protobuf fields encode/decode roundtrip
        let mut proto_fields = BTreeMap::new();
        proto_fields.insert(1u32, "ticket_id".into());
        proto_fields.insert(2u32, "priority".into());
        let wire = encode_protobuf_from_json_with_fields(
            &json!({ "ticket_id": "T-55", "priority": 3 }),
            &proto_fields,
        )
        .unwrap();
        let decoded = decode_protobuf_to_json_with_fields(&wire, &proto_fields);
        assert_eq!(decoded["fields"]["1"], "T-55");
        assert_eq!(decoded["fields"]["2"], 3);
        assert_eq!(decoded["named_fields"]["ticket_id"], "T-55");
        assert_eq!(decoded["named_fields"]["priority"], 3);

        // 2. End-to-end filter + transform + route (local + remote + drop)
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = serde_json::to_vec(&json!({
                "items": [
                    { "id": "A-1", "kind": "bug", "sev": "p1", "title": "  Crash on startup  " },
                    { "id": "A-2", "kind": "noise", "sev": "p3", "title": "ignored" },
                    { "id": "A-3", "kind": "bug", "sev": "p2", "title": "Minor glitch" }
                ]
            }))
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "routed-bugs".into(),
                url: format!("http://{addr}/bugs"),
                extract_path: Some("items".into()),
                split_array: true,
                filter: Some(FilterExpr::Rule(FilterRule {
                    path: "kind".into(),
                    op: FilterOp::Eq,
                    value: json!("bug"),
                    case_insensitive: true,
                })),
                transform: Some(TransformSpec {
                    template: Some(json!({
                        "id": "{{id}}",
                        "sev": "{{sev}}",
                        "clean_title": "{{title | trim | lower}}"
                    })),
                    ..Default::default()
                }),
                routes: vec![
                    RouteRule {
                        name: "p1-triage".into(),
                        when: Some(FilterExpr::Rule(FilterRule {
                            path: "sev".into(),
                            op: FilterOp::Eq,
                            value: json!("p1"),
                            case_insensitive: true,
                        })),
                        target_queue: Some("agent:triage:p1".into()),
                        idempotency_template: Some("bug:{{id}}".into()),
                        priority: Some(20),
                        ..Default::default()
                    },
                    RouteRule {
                        name: "p1-remote".into(),
                        when: Some(FilterExpr::Rule(FilterRule {
                            path: "sev".into(),
                            op: FilterOp::Eq,
                            value: json!("p1"),
                            case_insensitive: true,
                        })),
                        target_queue: Some("laptop:alerts".into()),
                        ..Default::default()
                    },
                    RouteRule {
                        name: "drop-p2".into(),
                        when: Some(FilterExpr::Rule(FilterRule {
                            path: "sev".into(),
                            op: FilterOp::Eq,
                            value: json!("p2"),
                            case_insensitive: true,
                        })),
                        drop: true,
                        ..Default::default()
                    },
                ],
                route_match_mode: RouteMatchMode::All,
                ..Default::default()
            })
            .unwrap();

        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "routed-bugs".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.enqueued_count, 1); // A-1 -> local agent:triage:p1
        assert_eq!(res.remote_enqueues.len(), 1); // A-1 -> laptop:alerts
        assert_eq!(res.remote_enqueues[0].machine, "laptop");
        assert_eq!(res.remote_enqueues[0].queue, "alerts");
        assert_eq!(res.filtered_out, 2); // A-2 filtered out + A-3 dropped by route!

        let jobs = store
            .lock()
            .unwrap()
            .pull_work_queue_jobs("agent:triage:p1", 10, "w1", None, None)
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].payload["clean_title"], "crash on startup");
        assert_eq!(jobs[0].priority, 20);
    }

    #[test]
    fn circuit_breaker_opens_after_threshold_and_recovers() {
        let reg = AdapterResilienceRegistry::with_config(5, Duration::from_millis(25));
        for _ in 0..4 {
            reg.record_failure("flaky");
            assert!(reg.check_allow("flaky").is_ok());
        }
        reg.record_failure("flaky");
        assert!(reg.is_open("flaky"));
        assert!(reg.check_allow("flaky").is_err());

        std::thread::sleep(Duration::from_millis(35));
        // Half-open probe allowed once, second concurrent probe blocked
        assert!(reg.check_allow("flaky").is_ok());
        assert!(reg.check_allow("flaky").is_err());
        reg.record_success("flaky");
        assert!(!reg.is_open("flaky"));
        assert!(reg.check_allow("flaky").is_ok());
    }

    #[tokio::test]
    async fn high3_cross_origin_redirect_strips_mtls_client_cert_and_sensitive_headers_and_blocks_downgrade()
    {
        use lattice_ipc::x509::{CertRole, KeyAlg, generate_ca, issue_leaf};
        use lattice_storage::ApiAdapterTls;
        use rustls::server::WebPkiClientVerifier;
        use tokio_rustls::TlsAcceptor;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        let ca = generate_ca("Adapter Test CA", 365, KeyAlg::P256).unwrap();
        let srv_cert = issue_leaf(
            &ca.cert_pem,
            &ca.key_pem,
            "adapter-srv",
            CertRole::Server,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();
        let cli_cert = issue_leaf(
            &ca.cert_pem,
            &ca.key_pem,
            "adapter-cli",
            CertRole::Client,
            &[],
            &[],
            30,
            KeyAlg::P256,
        )
        .unwrap();

        {
            let mut st = store.lock().unwrap();
            st.vault_set_secret(&VaultSecretWriteInput {
                name: "test_ca".into(),
                kind: Some("cert".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(ca.cert_pem.as_bytes().to_vec()),
            })
            .unwrap();
            st.vault_set_secret(&VaultSecretWriteInput {
                name: "test_cli_cert".into(),
                kind: Some("cert".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(cli_cert.cert_pem.as_bytes().to_vec()),
            })
            .unwrap();
            st.vault_set_secret(&VaultSecretWriteInput {
                name: "test_cli_key".into(),
                kind: Some("key".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(cli_cert.key_pem.as_bytes().to_vec()),
            })
            .unwrap();
        }

        let make_optional_mtls_acceptor = || {
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut roots = RootCertStore::empty();
            for c in CertificateDer::pem_slice_iter(ca.cert_pem.as_bytes()) {
                roots.add(c.unwrap()).unwrap();
            }
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                    .allow_unauthenticated()
                    .build()
                    .unwrap();
            let certs: Vec<CertificateDer<'static>> =
                CertificateDer::pem_slice_iter(srv_cert.cert_pem.as_bytes())
                    .map(|r| r.unwrap())
                    .collect();
            let key = PrivateKeyDer::from_pem_slice(srv_cert.key_pem.as_bytes()).unwrap();
            let cfg = rustls::ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs, key)
                .unwrap();
            TlsAcceptor::from(Arc::new(cfg))
        };

        // Cross-origin HTTPS target server (different port -> different origin!)
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_port = target_listener.local_addr().unwrap().port();
        let target_acceptor = make_optional_mtls_acceptor();
        tokio::spawn(async move {
            let (tcp, _) = target_listener.accept().await.unwrap();
            let mut tls = target_acceptor.accept(tcp).await.unwrap();
            let had_client_cert = tls
                .get_ref()
                .1
                .peer_certificates()
                .is_some_and(|c| !c.is_empty());
            let mut buf = vec![0u8; 4096];
            let n = tls.read(&mut buf).await.unwrap_or(0);
            let req_str = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            let body = serde_json::to_vec(&json!({
                "had_client_cert": had_client_cert,
                "had_cookie": req_str.contains("cookie:"),
                "had_auth": req_str.contains("authorization:"),
                "had_proxy_auth": req_str.contains("proxy-authorization:"),
                "had_api_key": req_str.contains("x-api-key:"),
                "had_auth_token": req_str.contains("x-auth-token:"),
                "had_safe": req_str.contains("x-safe: keepme"),
            }))
            .unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = tls.write_all(resp.as_bytes()).await;
            let _ = tls.write_all(&body).await;
            let _ = tls.shutdown().await;
        });

        // Origin HTTPS server: 1st request redirects cross-origin to target HTTPS; 2nd redirects to plaintext HTTP
        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_port = origin_listener.local_addr().unwrap().port();
        let origin_acceptor = make_optional_mtls_acceptor();
        tokio::spawn(async move {
            for idx in 0..2 {
                let Ok((tcp, _)) = origin_listener.accept().await else {
                    break;
                };
                let mut tls = origin_acceptor.accept(tcp).await.unwrap();
                let had_client_cert = tls
                    .get_ref()
                    .1
                    .peer_certificates()
                    .is_some_and(|c| !c.is_empty());
                let mut buf = vec![0u8; 4096];
                let _ = tls.read(&mut buf).await;
                let loc = if idx == 0 {
                    assert!(had_client_cert, "origin must receive mTLS client cert");
                    format!("https://localhost:{target_port}/cross")
                } else {
                    format!("http://localhost:{target_port}/downgraded")
                };
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.shutdown().await;
            }
        });

        let mut hdrs = BTreeMap::new();
        hdrs.insert("Cookie".into(), "sid=secret_cookie".into());
        hdrs.insert("Authorization".into(), "Bearer static_tok".into());
        hdrs.insert("Proxy-Authorization".into(), "Basic cHJveHk=".into());
        hdrs.insert("X-API-Key".into(), "static_api_key".into());
        hdrs.insert("X-Auth-Token".into(), "static_auth_tok".into());
        hdrs.insert("X-Safe".into(), "keepme".into());

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "mtls-cross-origin".into(),
                url: format!("https://localhost:{origin_port}/start"),
                headers: hdrs,
                tls: Some(ApiAdapterTls {
                    ca_cert_secret: Some("test_ca".into()),
                    client_cert_secret: Some("test_cli_cert".into()),
                    client_key_secret: Some("test_cli_key".into()),
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 3,
                    same_origin_only: false,
                }),
                ..Default::default()
            })
            .unwrap();

        let res = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "mtls-cross-origin".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(res.ok);
        assert_eq!(res.data["had_client_cert"], json!(false));
        assert_eq!(res.data["had_cookie"], json!(false));
        assert_eq!(res.data["had_auth"], json!(false));
        assert_eq!(res.data["had_proxy_auth"], json!(false));
        assert_eq!(res.data["had_api_key"], json!(false));
        assert_eq!(res.data["had_auth_token"], json!(false));
        assert_eq!(res.data["had_safe"], json!(true));

        // 2. HTTPS -> HTTP downgrade MUST be blocked unconditionally even without Vault auth secrets!
        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "https-downgrade-no-secrets".into(),
                url: format!("https://localhost:{origin_port}/downgrade"),
                tls: Some(ApiAdapterTls {
                    ca_cert_secret: Some("test_ca".into()),
                    client_cert_secret: None,
                    client_key_secret: None,
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 3,
                    same_origin_only: false,
                }),
                ..Default::default()
            })
            .unwrap();

        let downgrade_err = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "https-downgrade-no-secrets".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            downgrade_err.contains("redirect downgrade"),
            "expected https->http downgrade rejection, got: {downgrade_err}"
        );
    }

    #[tokio::test]
    async fn high3_max_redirects_exceeded_errors_and_forbidden_header_pagination_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        // Server that always redirects 302 -> /next
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "redir-loop-test".into(),
                url: format!("http://{addr}/loop"),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 2,
                    same_origin_only: true,
                }),
                ..Default::default()
            })
            .unwrap();

        let err = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "redir-loop-test".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("exceeded maximum redirects (2)"),
            "expected max redirects error, got: {err}"
        );

        // Forbidden framing headers in header pagination MUST be rejected
        for bad_hdr in ["Host", "Transfer-Encoding", "Content-Length", "Trailer"] {
            let name = format!("bad-page-hdr-{}", bad_hdr.to_ascii_lowercase());
            store
                .lock()
                .unwrap()
                .upsert_api_adapter(&ApiAdapterUpsertInput {
                    name: name.clone(),
                    url: format!("http://{addr}/items"),
                    pagination: Some(AdapterPaginationConfig {
                        mode: "cursor".into(),
                        cursor_param: Some(bad_hdr.into()),
                        cursor_location: "header".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();

            let herr = invoke_api_adapter(
                store.clone(),
                AdapterInvokeRequest {
                    adapter_name: name,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
            assert!(
                herr.contains("forbidden HTTP framing header"),
                "expected forbidden header error for {bad_hdr}, got: {herr}"
            );
        }
    }

    #[test]
    fn high3_public_to_private_or_loopback_redirect_blocked() {
        use std::net::IpAddr;

        for blocked in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.0.1",
            "192.168.1.10",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::ffff:100.64.1.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                is_private_or_loopback_ip(ip),
                "expected {blocked} to be classified private/loopback"
            );
            assert!(
                check_redirect_ip_allowed(true, "evil.example", &[ip]).is_err(),
                "expected redirect from public -> {blocked} to be rejected"
            );
        }

        for public in ["93.184.216.34", "1.1.1.1", "2606:2800:220:1:248:1893:25c8:1946"] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(
                !is_private_or_loopback_ip(ip),
                "expected {public} to be public"
            );
            assert!(check_redirect_ip_allowed(true, "public.example", &[ip]).is_ok());
        }
    }

    #[test]
    fn outbound_adapter_tls_prefers_x25519mlkem768_with_classical_and_cipher_fallback() {
        let prov = outbound_pqc_crypto_provider();
        let groups: Vec<rustls::NamedGroup> = prov.kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(groups.first().copied(), Some(rustls::NamedGroup::X25519MLKEM768));
        assert!(groups.contains(&rustls::NamedGroup::X25519));
        assert!(groups.contains(&rustls::NamedGroup::secp256r1));

        let suites: Vec<rustls::CipherSuite> =
            prov.cipher_suites.iter().map(|s| s.suite()).collect();
        assert!(suites.contains(&rustls::CipherSuite::TLS13_AES_256_GCM_SHA384));
        assert!(suites.contains(&rustls::CipherSuite::TLS13_AES_128_GCM_SHA256));

        assert!(build_rustls_client_config(None, None, None).is_ok());
    }

    #[test]
    fn c3_ssrf_blocks_zero_net_nat64_siit_6to4_teredo_sitelocal_and_dual_record_dns() {
        use std::net::IpAddr;

        let blocked_ips = [
            "0.0.0.0",
            "0.1.2.3",
            "0.255.255.255",
            "::ffff:0.1.2.3",
            "64:ff9b::169.254.169.254",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "64:ff9b:1:abcd::127.0.0.1",
            "::ffff:0:127.0.0.1",
            "::ffff:0:169.254.169.254",
            "2002:7f00:0001::1",
            "2002:a9fe:a9fe::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "fec0::1",
            "febf::1", // wait: check febf is NOT fec0, only fec0..feff
        ];
        for raw in &blocked_ips[..blocked_ips.len() - 1] {
            let ip: IpAddr = raw.parse().unwrap();
            assert!(
                is_blocked_metadata_ip(ip),
                "expected {raw} to be blocked by is_blocked_metadata_ip"
            );
            assert!(
                is_private_or_loopback_ip(ip),
                "expected {raw} to be classified private/blocked"
            );
            assert!(
                validate_resolved_ips("evil.example", &[ip], false).is_err(),
                "expected validate_resolved_ips to reject {raw} even on hop 0"
            );
        }
        // Boundary check: febf::1 is not in fec0::/10, feff::1 IS in fec0::/10
        assert!(!is_blocked_transition_or_sitelocal_v6("febf::1".parse().unwrap()));
        assert!(is_blocked_transition_or_sitelocal_v6("feff::1".parse().unwrap()));

        // Dual-record DNS bypass: mixing public + private/loopback MUST be rejected!
        let pub_ip: IpAddr = "93.184.216.34".parse().unwrap();
        let priv_ip: IpAddr = "127.0.0.1".parse().unwrap();
        let err = validate_resolved_ips("dual.evil", &[pub_ip, priv_ip], false).unwrap_err();
        assert!(err.contains("mixed public and private/loopback"), "got: {err}");

        // Pure public sets session_was_public=true; subsequent retry/pagination resolving private MUST fail!
        assert_eq!(validate_resolved_ips("api.example", &[pub_ip], false).unwrap(), true);
        let rebind_err = validate_resolved_ips("api.example", &[priv_ip], true).unwrap_err();
        assert!(rebind_err.contains("refusing redirect from public host"), "got: {rebind_err}");
    }

    #[tokio::test]
    async fn crates_adapter_h1_scrubs_vault_secrets_from_etag_last_modified_location_url_cursor_and_errors()
    {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));
        let secret_val = "sk_live_vault_reflection_canary_987654/a+b";
        let secret_url = percent_encode_rfc3986(secret_val, false);
        let secret_b64 = b64_encode(secret_val.as_bytes());
        store
            .lock()
            .unwrap()
            .vault_set_secret(&VaultSecretWriteInput {
                name: "reflect_tok".into(),
                kind: Some("token".into()),
                description: String::new(),
                secret_bytes: Zeroizing::new(secret_val.as_bytes().to_vec()),
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sec_url_c = secret_url.clone();
        let sec_b64_c = secret_b64.clone();
        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_str.lines().next().unwrap_or("");
                if first_line.contains("/reflect-etag") {
                    let body = serde_json::to_vec(&json!({
                        "items": [{ "id": "1" }],
                        "next_cursor": format!("cur-{sec_b64_c}")
                    }))
                    .unwrap();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"etag-{secret_val}\"\r\nLast-Modified: lm-{sec_url_c}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                } else if first_line.contains("/reflect-redir") {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: /reflect-done?leaked={sec_url_c}&raw={secret_val}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else {
                    let body = br#"{"ok":true}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            }
        });

        {
            let mut st = store.lock().unwrap();
            st.upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "h1-etag".into(),
                url: format!("http://{addr}/reflect-etag"),
                auth: Some(ApiAdapterAuth {
                    kind: "bearer".into(),
                    secret_name: Some("reflect_tok".into()),
                    ..Default::default()
                }),
                extract_path: Some("items".into()),
                split_array: true,
                pagination: Some(AdapterPaginationConfig {
                    mode: "cursor".into(),
                    next_cursor_path: Some("next_cursor".into()),
                    max_pages: 1,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
            st.upsert_api_adapter(&ApiAdapterUpsertInput {
                name: "h1-redir".into(),
                url: format!("http://{addr}/reflect-redir"),
                auth: Some(ApiAdapterAuth {
                    kind: "bearer".into(),
                    secret_name: Some("reflect_tok".into()),
                    ..Default::default()
                }),
                redirect: Some(AdapterRedirectPolicy {
                    follow_redirects: true,
                    max_redirects: 2,
                    same_origin_only: true,
                }),
                ..Default::default()
            })
            .unwrap();
        }

        let r1 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "h1-etag".into(),
                use_cursor: true,
                cursor_scope: Some("sec".into()),
                skip_enqueue: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let r1_json = serde_json::to_string(&r1).unwrap();
        assert!(!r1_json.contains(secret_val));
        assert!(!r1_json.contains(&secret_url));
        assert!(!r1_json.contains(&secret_b64));

        let cur = store
            .lock()
            .unwrap()
            .get_adapter_cursor("h1-etag", "sec")
            .unwrap()
            .unwrap();
        let cur_json = serde_json::to_string(&cur).unwrap();
        assert!(!cur_json.contains(secret_val), "ETag leaked raw secret: {cur_json}");
        assert!(!cur_json.contains(&secret_url), "Last-Modified leaked url-encoded secret: {cur_json}");
        assert!(!cur_json.contains(&secret_b64), "cursor leaked base64 secret: {cur_json}");

        let r2 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: "h1-redir".into(),
                skip_enqueue: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!r2.url.contains(secret_val), "result.url leaked raw secret: {}", r2.url);
        assert!(!r2.url.contains(&secret_url), "result.url leaked url-encoded secret: {}", r2.url);
    }

    #[tokio::test]
    async fn circuit_breaker_raii_guard_releases_half_open_probe_on_4xx_drop_and_panic() {
        // 1. Dropped / cancelled guard releases half-open probe cleanly
        let reg = AdapterResilienceRegistry::with_config(1, Duration::from_millis(20));
        reg.record_failure("probe-drop");
        assert!(reg.is_open("probe-drop"));
        std::thread::sleep(Duration::from_millis(30));
        {
            let _guard = reg.acquire_permit("probe-drop").unwrap();
            // Concurrent second caller is blocked while probe is in flight
            assert!(reg.acquire_permit("probe-drop").is_err());
        } // _guard drops unsettled (simulating cancelled future or policy error)
        // Slot MUST be released — next caller can acquire immediately!
        let mut g2 = reg.acquire_permit("probe-drop").unwrap();
        g2.record_success();
        assert!(!reg.is_open("probe-drop"));

        // 2. Panic while holding guard still releases half-open probe without poisoning registry
        let reg2 = Arc::new(AdapterResilienceRegistry::with_config(1, Duration::from_millis(20)));
        reg2.record_failure("probe-panic");
        std::thread::sleep(Duration::from_millis(30));
        let reg2_c = reg2.clone();
        let _ = std::panic::catch_unwind(move || {
            let _guard = reg2_c.acquire_permit("probe-panic").unwrap();
            panic!("simulated probe panic");
        });
        assert!(reg2.acquire_permit("probe-panic").is_ok());

        // 3. End-to-end HTTP 404 (non-5xx) during half-open probe MUST NOT deadlock adapter!
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let adapter_name = format!("cb-404-no-deadlock-{}", std::process::id());
        store
            .lock()
            .unwrap()
            .upsert_api_adapter(&ApiAdapterUpsertInput {
                name: adapter_name.clone(),
                url: format!("http://{addr}/missing"),
                ..Default::default()
            })
            .unwrap();
        let res1 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: adapter_name.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(res1.status_code, 404);
        let res2 = invoke_api_adapter(
            store.clone(),
            AdapterInvokeRequest {
                adapter_name: adapter_name.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(res2.status_code, 404);
        global_resilience_registry().reset(&adapter_name);
    }
}
