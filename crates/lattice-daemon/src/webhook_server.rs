//! Zero-external-dependency, pure-Rust Tokio HTTP/1.1 inbound webhook receiver for Lattice.
//!
//! Security invariants:
//! - Constant-time HMAC-SHA256 / Bearer / custom-header authentication using `lattice_core::constant_time_eq`.
//! - Vault secrets decrypted into `zeroize::Zeroizing<Vec<u8>>` and never echoed in responses/errors.
//! - HMAC computed over the EXACT raw wire bytes before JSON parsing.
//! - `auth_mode == "none"` rejects cross-origin `Origin`, `X-Lattice-Webhook-Proxied: 1`, and
//!   non-loopback peers unless `allow_unauthenticated_remote == true` (`Origin` is always rejected
//!   for unauthenticated webhooks to block browser CSRF).
//! - Replay protection persisted in Fjall via `Storage::check_and_record_webhook_nonce`.
//! - Draft 2020-12 JSON Schema validation uses `jsonschema::PatternOptions::regex()` (linear-time,
//!   ReDoS-safe regex engine).
//! - Bounded concurrency (`Semaphore(64)`), 10s request deadline, 3s per-read timeout, 16 KiB header
//!   cap (`431`), 2 MiB body cap (`413`), strict `Content-Length` / `Transfer-Encoding: chunked`
//!   framing without request smuggling.
//! - Never holds `Mutex<Storage>` across `.await` points.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lattice_core::{constant_time_eq, hmac_sha256, sha256_hex};
use lattice_runtime::eval_mesh::FederationClient;
use lattice_runtime::pipeline_transform::{
    MachineQueueRef, apply_transform, eval_filter, evaluate_routes, extract_dot_path,
    parse_machine_queue_ref, render_string_template,
};
use lattice_storage::{Storage, StorageError, WebhookConfig, WorkQueuePushInput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, watch};
use zeroize::Zeroizing;

pub const DEFAULT_WEBHOOK_PORT: u16 = 4319;
pub const MAX_WEBHOOK_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_WEBHOOK_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CONCURRENT_WEBHOOK_CONNS: usize = 64;
pub const MAX_WEBHOOK_SPLIT_ITEMS: usize = 500;

const TOTAL_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const PER_READ_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CHUNKED_WIRE_OVERHEAD_BYTES: usize = 64 * 1024;
const MAX_STRIPE_V1_SIGNATURES: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookServerStatus {
    pub enabled: bool,
    pub bind_addr: String,
    pub port: u16,
    pub total_received: u64,
    pub total_accepted: u64,
    pub total_rejected: u64,
}

const MAX_INMEM_REPLAY_CACHE: usize = 16_384;

#[derive(Default)]
struct ReplayGuardState {
    /// Nonces currently being processed (released automatically if request fails before commit).
    inflight: HashSet<(String, String)>,
    /// Recently committed nonces mapped to `expires_at_ms` so duplicate deliveries fail fast
    /// before enqueueing, while transient 5xx enqueue failures never burn the nonce.
    committed: HashMap<(String, String), i64>,
}

struct InflightNonceGuard {
    state: Arc<Mutex<ReplayGuardState>>,
    keys: Vec<(String, String)>,
}

impl Drop for InflightNonceGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.lock() {
            for k in &self.keys {
                g.inflight.remove(k);
            }
        }
    }
}

pub struct WebhookRuntime {
    store: Arc<Mutex<Storage>>,
    queue_notify: Arc<Notify>,
    federation: FederationClient,
    enabled: AtomicBool,
    total_received: AtomicU64,
    total_accepted: AtomicU64,
    total_rejected: AtomicU64,
    bound_addr: SocketAddr,
    replay_guard: Arc<Mutex<ReplayGuardState>>,
}

impl WebhookRuntime {
    pub fn new(
        store: Arc<Mutex<Storage>>,
        queue_notify: Arc<Notify>,
        federation: FederationClient,
        bound_addr: SocketAddr,
    ) -> Self {
        Self {
            store,
            queue_notify,
            federation,
            enabled: AtomicBool::new(true),
            total_received: AtomicU64::new(0),
            total_accepted: AtomicU64::new(0),
            total_rejected: AtomicU64::new(0),
            bound_addr,
            replay_guard: Arc::new(Mutex::new(ReplayGuardState::default())),
        }
    }

    fn reserve_nonces(&self, slug: &str, nonces: &[String]) -> Option<InflightNonceGuard> {
        if nonces.is_empty() {
            return Some(InflightNonceGuard {
                state: Arc::clone(&self.replay_guard),
                keys: Vec::new(),
            });
        }
        let now_ms = now_epoch_ms();
        let mut g = self.replay_guard.lock().unwrap();
        let mut keys = Vec::with_capacity(nonces.len());
        for nonce in nonces {
            let key = (slug.to_string(), nonce.clone());
            if g.inflight.contains(&key) {
                return None;
            }
            if let Some(&exp) = g.committed.get(&key) {
                if exp > now_ms {
                    return None;
                }
                g.committed.remove(&key);
            }
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        for k in &keys {
            g.inflight.insert(k.clone());
        }
        Some(InflightNonceGuard {
            state: Arc::clone(&self.replay_guard),
            keys,
        })
    }

    fn mark_nonce_committed(&self, slug: &str, nonce: &str, ttl_secs: u64) {
        let now_ms = now_epoch_ms();
        let eff_ttl_ms = i64::try_from(ttl_secs.clamp(1, 7 * 86_400).saturating_mul(1000))
            .unwrap_or(86_400_000);
        let expires_at_ms = now_ms.saturating_add(eff_ttl_ms);
        let mut g = self.replay_guard.lock().unwrap();
        if g.committed.len() >= MAX_INMEM_REPLAY_CACHE {
            g.committed.retain(|_, &mut exp| exp > now_ms);
            if g.committed.len() >= MAX_INMEM_REPLAY_CACHE {
                g.committed.clear();
            }
        }
        g.committed
            .insert((slug.to_string(), nonce.to_string()), expires_at_ms);
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn status(&self) -> WebhookServerStatus {
        WebhookServerStatus {
            enabled: self.enabled.load(Ordering::Relaxed),
            bind_addr: self.bound_addr.to_string(),
            port: self.bound_addr.port(),
            total_received: self.total_received.load(Ordering::Relaxed),
            total_accepted: self.total_accepted.load(Ordering::Relaxed),
            total_rejected: self.total_rejected.load(Ordering::Relaxed),
        }
    }

    fn record_received(&self) {
        self.total_received.fetch_add(1, Ordering::Relaxed);
    }

    fn record_accepted(&self) {
        self.total_accepted.fetch_add(1, Ordering::Relaxed);
    }

    fn record_rejected(&self) {
        self.total_rejected.fetch_add(1, Ordering::Relaxed);
    }
}

/// Spawns the built-in pure-Rust Tokio HTTP/1.1 inbound webhook receiver.
///
/// Defaults to `127.0.0.1` and tries `[preferred_port.unwrap_or(DEFAULT_WEBHOOK_PORT), 14319, 24319, 0]`,
/// rejecting port `22` and privileged ports `< 1024` (except `0` for ephemeral test binding).
pub async fn spawn_webhook_ingest_server(
    store: Arc<Mutex<Storage>>,
    queue_notify: Arc<Notify>,
    federation: FederationClient,
    preferred_port: Option<u16>,
    bind_host: Option<String>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(Arc<WebhookRuntime>, tokio::task::JoinHandle<()>), String> {
    let host = bind_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("127.0.0.1")
        .to_string();
    if host.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!("invalid webhook bind host '{host}'"));
    }

    let env_port = std::env::var("LATTICE_WEBHOOK_PORT")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u16>()
                .map_err(|_| format!("invalid LATTICE_WEBHOOK_PORT '{s}'"))
        })
        .transpose()?;

    let pref = preferred_port.or(env_port);
    if let Some(p) = pref {
        if p == 22 {
            return Err(
                "port 22 is a privileged SSH port and cannot be used for the webhook server".into(),
            );
        }
        if p > 0 && p < 1024 {
            return Err(format!(
                "port {p} is a privileged port (< 1024) and cannot be used for the webhook server"
            ));
        }
    }

    let candidates: Vec<u16> = if pref == Some(0) {
        vec![0]
    } else {
        let first = pref.unwrap_or(DEFAULT_WEBHOOK_PORT);
        let mut list = vec![first];
        for fallback in [14319u16, 24319u16, 0u16] {
            if !list.contains(&fallback) {
                list.push(fallback);
            }
        }
        list
    };

    let mut listener_opt = None;
    let mut last_err = String::new();
    for port in candidates {
        match TcpListener::bind((host.as_str(), port)).await {
            Ok(l) => {
                listener_opt = Some(l);
                break;
            }
            Err(e) => {
                last_err = format!("{host}:{port}: {e}");
            }
        }
    }
    let listener = listener_opt.ok_or_else(|| {
        format!("failed to bind webhook HTTP listener on {host} (last error: {last_err})")
    })?;
    let bound_addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read bound webhook socket addr: {e}"))?;

    let runtime = Arc::new(WebhookRuntime::new(
        store,
        queue_notify,
        federation,
        bound_addr,
    ));
    let rt_loop = Arc::clone(&runtime);
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_WEBHOOK_CONNS));

    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer_addr)) => {
                            let Ok(permit) = sem.clone().try_acquire_owned() else {
                                drop(stream);
                                continue;
                            };
                            let rt = Arc::clone(&rt_loop);
                            let is_loopback = peer_addr.ip().is_loopback();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let _ = tokio::time::timeout(
                                    TOTAL_REQUEST_TIMEOUT,
                                    handle_webhook_http_connection(stream, rt, is_loopback),
                                )
                                .await;
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                    }
                }
            }
        }
        rt_loop.enabled.store(false, Ordering::Relaxed);
    });

    Ok((runtime, handle))
}

/// Validates a webhook URL slug parameter (`[a-zA-Z0-9._-]`, 1..=64 chars, no `..`, no `/`).
fn is_valid_webhook_slug_param(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && !slug.contains("..")
        && !slug.contains('/')
        && slug
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

enum BodyReadError {
    TooLarge,
    Timeout,
    Malformed(String),
}

async fn handle_webhook_http_connection(
    mut stream: TcpStream,
    runtime: Arc<WebhookRuntime>,
    is_loopback_peer: bool,
) {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;

    // 1. Read HTTP request headers up to MAX_WEBHOOK_HEADER_BYTES (16 KiB)
    loop {
        if let Some(pos) = find_header_end(&buf, 0) {
            if pos > MAX_WEBHOOK_HEADER_BYTES {
                let _ = write_http_json(
                    &mut stream,
                    431,
                    &json!({ "ok": false, "error": "request header fields too large" }),
                )
                .await;
                return;
            }
            header_end = Some(pos + 4);
            break;
        }
        if buf.len() > MAX_WEBHOOK_HEADER_BYTES {
            let _ = write_http_json(
                &mut stream,
                431,
                &json!({ "ok": false, "error": "request header fields too large" }),
            )
            .await;
            return;
        }

        let n = match tokio::time::timeout(PER_READ_TIMEOUT, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => n,
            Err(_) => {
                let _ = write_http_json(
                    &mut stream,
                    408,
                    &json!({ "ok": false, "error": "request timeout" }),
                )
                .await;
                return;
            }
            Ok(Err(_)) => return,
        };
        let prev_len = buf.len();
        buf.extend_from_slice(&tmp[..n]);
        let scan_from = prev_len.saturating_sub(3);
        if let Some(pos) = find_header_end(&buf, scan_from) {
            if pos > MAX_WEBHOOK_HEADER_BYTES {
                let _ = write_http_json(
                    &mut stream,
                    431,
                    &json!({ "ok": false, "error": "request header fields too large" }),
                )
                .await;
                return;
            }
            header_end = Some(pos + 4);
            break;
        }
    }

    let Some(he) = header_end else {
        if !buf.is_empty() {
            let _ = write_http_json(
                &mut stream,
                400,
                &json!({ "ok": false, "error": "malformed HTTP request" }),
            )
            .await;
        }
        return;
    };

    let head_bytes = &buf[..he - 4];
    let Ok(head_str) = std::str::from_utf8(head_bytes) else {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "non-UTF8 HTTP headers" }),
        )
        .await;
        return;
    };

    let mut lines = head_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut rl_parts = request_line.split_whitespace();
    let Some(method) = rl_parts.next() else {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "malformed request line" }),
        )
        .await;
        return;
    };
    let Some(target) = rl_parts.next() else {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "malformed request line" }),
        )
        .await;
        return;
    };
    let Some(version) = rl_parts.next() else {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "malformed request line" }),
        )
        .await;
        return;
    };
    if rl_parts.next().is_some()
        || !matches!(version, "HTTP/1.1" | "HTTP/1.0")
        || !target.starts_with('/')
        || target.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "invalid HTTP request target or version" }),
        )
        .await;
        return;
    }
    let path = target.split('?').next().unwrap_or(target);

    // 2. Parse headers cleanly, rejecting conflicting duplicate Content-Length & smuggling
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut content_length: Option<usize> = None;
    let mut transfer_encodings: Vec<String> = Vec::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((raw_name, raw_val)) = line.split_once(':') else {
            let _ = write_http_json(
                &mut stream,
                400,
                &json!({ "ok": false, "error": "malformed HTTP header" }),
            )
            .await;
            return;
        };
        let name = raw_name.trim().to_ascii_lowercase();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            let _ = write_http_json(
                &mut stream,
                400,
                &json!({ "ok": false, "error": "invalid HTTP header name" }),
            )
            .await;
            return;
        }
        let val = raw_val.trim();
        if val
            .bytes()
            .any(|b| b == 0 || b == 0x7f || (b < 0x20 && b != b'\t'))
        {
            let _ = write_http_json(
                &mut stream,
                400,
                &json!({ "ok": false, "error": "invalid HTTP header value" }),
            )
            .await;
            return;
        }

        // Strip Connection cleanly; responses always enforce Connection: close
        if name == "connection" {
            continue;
        }

        if name == "content-length" {
            for token in val.split(',') {
                let t = token.trim();
                if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
                    let _ = write_http_json(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": "invalid Content-Length header" }),
                    )
                    .await;
                    return;
                }
                let parsed = match t.parse::<usize>() {
                    Ok(n) => n,
                    Err(_) => {
                        let _ = write_http_json(
                            &mut stream,
                            413,
                            &json!({ "ok": false, "error": "payload too large" }),
                        )
                        .await;
                        return;
                    }
                };
                if let Some(prev) = content_length
                    && prev != parsed
                {
                    let _ = write_http_json(
                        &mut stream,
                        400,
                        &json!({ "ok": false, "error": "conflicting Content-Length headers" }),
                    )
                    .await;
                    return;
                }
                if parsed > MAX_WEBHOOK_BODY_BYTES {
                    let _ = write_http_json(
                        &mut stream,
                        413,
                        &json!({ "ok": false, "error": "payload too large" }),
                    )
                    .await;
                    return;
                }
                content_length = Some(parsed);
            }
            headers.insert(name, content_length.unwrap_or(0).to_string());
            continue;
        }

        if name == "transfer-encoding" {
            for tok in val.split(',') {
                let c = tok.trim().to_ascii_lowercase();
                if !c.is_empty() {
                    transfer_encodings.push(c);
                }
            }
            headers.insert(name, val.to_string());
            continue;
        }

        headers
            .entry(name)
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(val);
            })
            .or_insert_with(|| val.to_string());
    }

    // RFC 9112 §6.3: reject messages carrying both Transfer-Encoding and Content-Length
    if !transfer_encodings.is_empty() && content_length.is_some() {
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "conflicting Transfer-Encoding and Content-Length" }),
        )
        .await;
        return;
    }

    // 3. Health endpoint (GET /health) does not require reading a body
    if method == "GET" && path == "/health" {
        let _ = write_http_json(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "service": "lattice-webhook",
                "port": runtime.bound_addr.port(),
            }),
        )
        .await;
        return;
    }

    let Some(slug) = path.strip_prefix("/webhooks/") else {
        let _ = write_http_json(
            &mut stream,
            404,
            &json!({ "ok": false, "error": "not found" }),
        )
        .await;
        return;
    };

    if method != "POST" {
        let _ = write_http_json(
            &mut stream,
            405,
            &json!({ "ok": false, "error": "method not allowed" }),
        )
        .await;
        return;
    }

    if !is_valid_webhook_slug_param(slug) {
        runtime.record_received();
        runtime.record_rejected();
        let _ = write_http_json(
            &mut stream,
            400,
            &json!({ "ok": false, "error": "invalid webhook slug" }),
        )
        .await;
        return;
    }

    // 4. Read request body (Transfer-Encoding: chunked or Content-Length, capped at 2 MiB)
    let trailing = &buf[he..];
    let body_res = if !transfer_encodings.is_empty() {
        if transfer_encodings.as_slice() != ["chunked"] {
            Err(BodyReadError::Malformed(
                "unsupported Transfer-Encoding".into(),
            ))
        } else {
            read_chunked_body(&mut stream, trailing, MAX_WEBHOOK_BODY_BYTES).await
        }
    } else if let Some(cl) = content_length {
        read_fixed_body(&mut stream, trailing, cl).await
    } else {
        Ok(Vec::new())
    };

    let raw_body = match body_res {
        Ok(b) => b,
        Err(BodyReadError::TooLarge) => {
            runtime.record_received();
            runtime.record_rejected();
            let _ = write_http_json(
                &mut stream,
                413,
                &json!({ "ok": false, "error": "payload too large" }),
            )
            .await;
            return;
        }
        Err(BodyReadError::Timeout) => {
            runtime.record_received();
            runtime.record_rejected();
            let _ = write_http_json(
                &mut stream,
                408,
                &json!({ "ok": false, "error": "request body timeout" }),
            )
            .await;
            return;
        }
        Err(BodyReadError::Malformed(msg)) => {
            runtime.record_received();
            runtime.record_rejected();
            let _ = write_http_json(
                &mut stream,
                400,
                &json!({ "ok": false, "error": msg }),
            )
            .await;
            return;
        }
    };

    let (status, resp_body) =
        process_webhook_request(&runtime, slug, &headers, &raw_body, is_loopback_peer, false).await;
    let _ = write_http_json(&mut stream, status, &resp_body).await;
}

fn find_header_end(buf: &[u8], start: usize) -> Option<usize> {
    if start >= buf.len() {
        return None;
    }
    buf[start..]
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|rel| start + rel)
}

async fn read_fixed_body(
    stream: &mut TcpStream,
    initial: &[u8],
    content_length: usize,
) -> Result<Vec<u8>, BodyReadError> {
    if content_length > MAX_WEBHOOK_BODY_BYTES {
        return Err(BodyReadError::TooLarge);
    }
    let mut body = Vec::with_capacity(content_length.min(64 * 1024));
    let take_initial = initial.len().min(content_length);
    body.extend_from_slice(&initial[..take_initial]);

    let mut tmp = [0u8; 8192];
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(tmp.len());
        let n = match tokio::time::timeout(PER_READ_TIMEOUT, stream.read(&mut tmp[..to_read])).await
        {
            Ok(Ok(0)) => {
                return Err(BodyReadError::Malformed("truncated request body".into()));
            }
            Ok(Ok(n)) => n,
            Err(_) => return Err(BodyReadError::Timeout),
            Ok(Err(_)) => {
                return Err(BodyReadError::Malformed(
                    "failed to read request body".into(),
                ));
            }
        };
        body.extend_from_slice(&tmp[..n]);
    }
    Ok(body)
}

async fn read_more_chunked(
    stream: &mut TcpStream,
    wire: &mut Vec<u8>,
    pos: &mut usize,
    total_wire_read: &mut usize,
    max_wire_bytes: usize,
    tmp: &mut [u8; 8192],
) -> Result<(), BodyReadError> {
    if *pos > 4096 {
        wire.drain(..*pos);
        *pos = 0;
    }
    let n = match tokio::time::timeout(PER_READ_TIMEOUT, stream.read(tmp)).await {
        Ok(Ok(0)) => {
            return Err(BodyReadError::Malformed(
                "unexpected EOF in chunked body".into(),
            ));
        }
        Ok(Ok(n)) => n,
        Err(_) => return Err(BodyReadError::Timeout),
        Ok(Err(_)) => {
            return Err(BodyReadError::Malformed(
                "failed to read chunked body".into(),
            ));
        }
    };
    *total_wire_read = total_wire_read.saturating_add(n);
    if *total_wire_read > max_wire_bytes {
        return Err(BodyReadError::TooLarge);
    }
    wire.extend_from_slice(&tmp[..n]);
    Ok(())
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    initial: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let max_wire_bytes = max_bytes.saturating_add(MAX_CHUNKED_WIRE_OVERHEAD_BYTES);
    let mut wire = Vec::with_capacity(initial.len().min(64 * 1024));
    wire.extend_from_slice(initial);
    let mut total_wire_read = wire.len();
    let mut pos = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 8192];

    loop {
        // Read chunk-size line terminated by CRLF
        let crlf_rel = loop {
            if let Some(rel) = wire[pos..].windows(2).position(|w| w == b"\r\n") {
                break rel;
            }
            if wire.len() - pos > 1024 {
                return Err(BodyReadError::Malformed("chunk size line too long".into()));
            }
            read_more_chunked(
                stream,
                &mut wire,
                &mut pos,
                &mut total_wire_read,
                max_wire_bytes,
                &mut tmp,
            )
            .await?;
        };

        let line = std::str::from_utf8(&wire[pos..pos + crlf_rel])
            .map_err(|_| BodyReadError::Malformed("non-UTF8 chunk size".into()))?;
        let hex_size = line.split(';').next().unwrap_or("").trim();
        if hex_size.is_empty()
            || hex_size.len() > 16
            || !hex_size.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(BodyReadError::Malformed("invalid chunk size".into()));
        }
        let chunk_len = usize::from_str_radix(hex_size, 16)
            .map_err(|_| BodyReadError::Malformed("chunk size overflow".into()))?;
        pos += crlf_rel + 2;

        if chunk_len == 0 {
            // Drain optional trailer section ending with CRLF
            let mut trailer_bytes = 0usize;
            loop {
                while wire.len() - pos < 2 {
                    read_more_chunked(
                        stream,
                        &mut wire,
                        &mut pos,
                        &mut total_wire_read,
                        max_wire_bytes,
                        &mut tmp,
                    )
                    .await?;
                }
                if &wire[pos..pos + 2] == b"\r\n" {
                    break;
                }
                if let Some(rel) = wire[pos..].windows(2).position(|w| w == b"\r\n") {
                    trailer_bytes = trailer_bytes.saturating_add(rel + 2);
                    if trailer_bytes > MAX_WEBHOOK_HEADER_BYTES {
                        return Err(BodyReadError::Malformed("chunk trailers too large".into()));
                    }
                    pos += rel + 2;
                } else {
                    if wire.len() - pos > MAX_WEBHOOK_HEADER_BYTES {
                        return Err(BodyReadError::Malformed("chunk trailers too large".into()));
                    }
                    read_more_chunked(
                        stream,
                        &mut wire,
                        &mut pos,
                        &mut total_wire_read,
                        max_wire_bytes,
                        &mut tmp,
                    )
                    .await?;
                }
            }
            break;
        }

        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(BodyReadError::TooLarge);
        }

        let needed = chunk_len
            .checked_add(2)
            .ok_or_else(|| BodyReadError::Malformed("chunk length overflow".into()))?;
        while wire.len() - pos < needed {
            read_more_chunked(
                stream,
                &mut wire,
                &mut pos,
                &mut total_wire_read,
                max_wire_bytes,
                &mut tmp,
            )
            .await?;
        }
        out.extend_from_slice(&wire[pos..pos + chunk_len]);
        pos += chunk_len;
        if &wire[pos..pos + 2] != b"\r\n" {
            return Err(BodyReadError::Malformed(
                "missing trailing CRLF after chunk data".into(),
            ));
        }
        pos += 2;
    }

    Ok(out)
}

async fn write_http_json(stream: &mut TcpStream, status: u16, body: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

fn normalize_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        out.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    out
}

fn is_truthy_header_value(val: &str) -> bool {
    val.split(',').any(|tok| {
        matches!(
            tok.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn is_remote_or_proxied_webhook(
    is_loopback_peer: bool,
    norm_headers: &BTreeMap<String, String>,
) -> bool {
    if !is_loopback_peer {
        return true;
    }
    if norm_headers
        .get("x-lattice-webhook-proxied")
        .is_some_and(|v| is_truthy_header_value(v))
    {
        return true;
    }
    if norm_headers
        .get("x-lattice-mesh-peer")
        .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    if norm_headers
        .get("x-lattice-mesh-remote")
        .is_some_and(|v| is_truthy_header_value(v))
    {
        return true;
    }
    for proxy_hdr in [
        "x-forwarded-for",
        "forwarded",
        "cf-connecting-ip",
        "x-real-ip",
    ] {
        if norm_headers
            .get(proxy_hdr)
            .is_some_and(|v| !v.trim().is_empty())
        {
            return true;
        }
    }
    false
}

fn decode_hex_32(raw: &str) -> Option<[u8; 32]> {
    let h = raw.trim();
    if h.len() != 64 || !h.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = h.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Pure-Rust RFC 4648 standard Base64 decoder (zero external crates).
fn decode_base64(raw: &str) -> Result<Vec<u8>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = s.as_bytes();
    if bytes.len() % 4 != 0 {
        return Err("invalid base64 length".into());
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    let mut saw_pad = false;

    for chunk in bytes.chunks_exact(4) {
        if saw_pad {
            return Err("unexpected data after base64 padding".into());
        }
        let a = b64_val(chunk[0]).ok_or_else(|| "invalid base64 character".to_string())?;
        let b = b64_val(chunk[1]).ok_or_else(|| "invalid base64 character".to_string())?;
        out.push((a << 2) | (b >> 4));

        if chunk[2] == b'=' {
            if chunk[3] != b'=' {
                return Err("malformed base64 padding".into());
            }
            if (b & 0x0f) != 0 {
                return Err("non-canonical base64 padding bits".into());
            }
            saw_pad = true;
            continue;
        }
        let c = b64_val(chunk[2]).ok_or_else(|| "invalid base64 character".to_string())?;
        out.push((b << 4) | (c >> 2));

        if chunk[3] == b'=' {
            if (c & 0x03) != 0 {
                return Err("non-canonical base64 padding bits".into());
            }
            saw_pad = true;
            continue;
        }
        let d = b64_val(chunk[3]).ok_or_else(|| "invalid base64 character".to_string())?;
        out.push((c << 6) | d);
    }

    Ok(out)
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Computes a signature-bound replay key `sig:<sha256("sig:" + slug + ":" + sig_hex + ":" + body)>`
/// for ALL `hmac_sha256` webhook formats (`github`, `stripe`, `hex`, `base64`).
fn build_hmac_sig_replay_nonce(slug: &str, verified_mac: &[u8; 32], raw_body: &[u8]) -> String {
    let sig_hex = bytes_to_hex_lower(verified_mac);
    let mut buf = Vec::with_capacity(4 + slug.len() + 1 + sig_hex.len() + 1 + raw_body.len());
    buf.extend_from_slice(b"sig:");
    buf.extend_from_slice(slug.as_bytes());
    buf.push(b':');
    buf.extend_from_slice(sig_hex.as_bytes());
    buf.push(b':');
    buf.extend_from_slice(raw_body);
    format!("sig:{}", sha256_hex(&buf))
}

struct StripeHeaderParts {
    timestamp_str: String,
    timestamp: i64,
    v1_hexes: Vec<String>,
}

fn parse_stripe_signature_header(header_val: &str) -> Option<StripeHeaderParts> {
    let mut timestamp_str: Option<String> = None;
    let mut timestamp: Option<i64> = None;
    let mut v1_hexes = Vec::new();

    for part in header_val.split(',') {
        let p = part.trim();
        let Some((k, v)) = p.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key == "t" {
            if timestamp.is_some() {
                return None;
            }
            let ts = val.parse::<i64>().ok()?;
            timestamp_str = Some(val.to_string());
            timestamp = Some(ts);
        } else if key == "v1" && !val.is_empty() {
            if v1_hexes.len() >= MAX_STRIPE_V1_SIGNATURES {
                return None;
            }
            v1_hexes.push(val.to_string());
        }
    }

    let ts_str = timestamp_str?;
    let ts = timestamp?;
    if v1_hexes.is_empty() {
        return None;
    }
    Some(StripeHeaderParts {
        timestamp_str: ts_str,
        timestamp: ts,
        v1_hexes,
    })
}

fn decrypt_webhook_secret(
    store: &Arc<Mutex<Storage>>,
    cfg: &WebhookConfig,
) -> Result<Zeroizing<Vec<u8>>, (u16, Value)> {
    let Some(ref secret_name) = cfg.secret_name else {
        return Err((401, json!({ "ok": false, "error": "authentication failed" })));
    };
    let st = store.lock().unwrap();
    st.vault_decrypt_internal_only(secret_name)
        .map_err(|_| (401, json!({ "ok": false, "error": "authentication failed" })))
}

fn verify_timestamp_header(
    cfg: &WebhookConfig,
    headers: &BTreeMap<String, String>,
) -> Result<Option<String>, (u16, Value)> {
    let Some(ref ts_hdr) = cfg.timestamp_header else {
        return Ok(None);
    };
    let key = ts_hdr.to_ascii_lowercase();
    let Some(raw) = headers.get(&key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Err((
            401,
            json!({ "ok": false, "error": "missing signature timestamp" }),
        ));
    };
    let ts = raw.parse::<i64>().map_err(|_| {
        (
            401,
            json!({ "ok": false, "error": "invalid signature timestamp" }),
        )
    })?;
    let skew = now_epoch_secs().abs_diff(ts);
    if skew > cfg.max_skew_secs {
        return Err((
            401,
            json!({ "ok": false, "error": "signature timestamp outside allowed skew" }),
        ));
    }
    Ok(Some(raw.to_string()))
}

fn verify_webhook_auth(
    store: &Arc<Mutex<Storage>>,
    cfg: &WebhookConfig,
    headers: &BTreeMap<String, String>,
    raw_body: &[u8],
    is_loopback_peer: bool,
) -> Result<Option<String>, (u16, Value)> {
    match cfg.auth_mode.as_str() {
        "hmac_sha256" => {
            let secret = decrypt_webhook_secret(store, cfg)?;
            match cfg.auth_format.as_str() {
                "github" => {
                    let hdr_name = cfg
                        .signature_header
                        .as_deref()
                        .unwrap_or("x-hub-signature-256")
                        .to_ascii_lowercase();
                    let Some(sig_raw) = headers.get(&hdr_name) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "missing webhook signature" }),
                        ));
                    };
                    let prefix = cfg.signature_prefix.as_deref().unwrap_or("sha256=");
                    let Some(hex_part) = sig_raw.strip_prefix(prefix) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    };
                    let Some(provided) = decode_hex_32(hex_part) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    };
                    let expected = hmac_sha256(secret.as_slice(), raw_body);
                    if !constant_time_eq(&expected, &provided) {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    }
                    Ok(Some(build_hmac_sig_replay_nonce(&cfg.slug, &expected, raw_body)))
                }
                "stripe" => {
                    let hdr_name = cfg
                        .signature_header
                        .as_deref()
                        .unwrap_or("stripe-signature")
                        .to_ascii_lowercase();
                    let Some(sig_raw) = headers.get(&hdr_name) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "missing Stripe signature" }),
                        ));
                    };
                    let Some(parsed) = parse_stripe_signature_header(sig_raw) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid Stripe signature" }),
                        ));
                    };
                    let skew = now_epoch_secs().abs_diff(parsed.timestamp);
                    if skew > cfg.max_skew_secs {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "signature timestamp outside allowed skew" }),
                        ));
                    }

                    let mut signed = Vec::with_capacity(parsed.timestamp_str.len() + 1 + raw_body.len());
                    signed.extend_from_slice(parsed.timestamp_str.as_bytes());
                    signed.push(b'.');
                    signed.extend_from_slice(raw_body);
                    let expected = hmac_sha256(secret.as_slice(), &signed);

                    let mut matched_v1: Option<String> = None;
                    for v1 in &parsed.v1_hexes {
                        if let Some(provided) = decode_hex_32(v1)
                            && constant_time_eq(&expected, &provided)
                        {
                            matched_v1 = Some(v1.to_ascii_lowercase());
                        }
                    }
                    let Some(_v1_matched) = matched_v1 else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid Stripe signature" }),
                        ));
                    };
                    Ok(Some(build_hmac_sig_replay_nonce(&cfg.slug, &expected, raw_body)))
                }
                "hex" => {
                    let ts_prefix = verify_timestamp_header(cfg, headers)?;
                    let hdr_name = cfg
                        .signature_header
                        .as_deref()
                        .unwrap_or("x-webhook-signature")
                        .to_ascii_lowercase();
                    let Some(sig_raw) = headers.get(&hdr_name) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "missing webhook signature" }),
                        ));
                    };
                    let hex_part = if let Some(ref pfx) = cfg.signature_prefix {
                        let Some(rest) = sig_raw.strip_prefix(pfx.as_str()) else {
                            return Err((
                                401,
                                json!({ "ok": false, "error": "invalid webhook signature" }),
                            ));
                        };
                        rest
                    } else {
                        sig_raw.strip_prefix("sha256=").unwrap_or(sig_raw)
                    };
                    let Some(provided) = decode_hex_32(hex_part) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    };
                    let expected = if let Some(ts) = ts_prefix {
                        let mut signed = Vec::with_capacity(ts.len() + 1 + raw_body.len());
                        signed.extend_from_slice(ts.as_bytes());
                        signed.push(b'.');
                        signed.extend_from_slice(raw_body);
                        hmac_sha256(secret.as_slice(), &signed)
                    } else {
                        hmac_sha256(secret.as_slice(), raw_body)
                    };
                    if !constant_time_eq(&expected, &provided) {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    }
                    Ok(Some(build_hmac_sig_replay_nonce(&cfg.slug, &expected, raw_body)))
                }
                "base64" => {
                    let ts_prefix = verify_timestamp_header(cfg, headers)?;
                    let hdr_name = cfg
                        .signature_header
                        .as_deref()
                        .unwrap_or("x-webhook-signature")
                        .to_ascii_lowercase();
                    let Some(sig_raw) = headers.get(&hdr_name) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "missing webhook signature" }),
                        ));
                    };
                    let b64_part = if let Some(ref pfx) = cfg.signature_prefix {
                        let Some(rest) = sig_raw.strip_prefix(pfx.as_str()) else {
                            return Err((
                                401,
                                json!({ "ok": false, "error": "invalid webhook signature" }),
                            ));
                        };
                        rest
                    } else {
                        sig_raw
                    };
                    let Ok(provided) = decode_base64(b64_part) else {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    };
                    if provided.len() != 32 {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    }
                    let expected = if let Some(ts) = ts_prefix {
                        let mut signed = Vec::with_capacity(ts.len() + 1 + raw_body.len());
                        signed.extend_from_slice(ts.as_bytes());
                        signed.push(b'.');
                        signed.extend_from_slice(raw_body);
                        hmac_sha256(secret.as_slice(), &signed)
                    } else {
                        hmac_sha256(secret.as_slice(), raw_body)
                    };
                    if !constant_time_eq(&expected, &provided) {
                        return Err((
                            401,
                            json!({ "ok": false, "error": "invalid webhook signature" }),
                        ));
                    }
                    Ok(Some(build_hmac_sig_replay_nonce(&cfg.slug, &expected, raw_body)))
                }
                _ => Err((401, json!({ "ok": false, "error": "authentication failed" }))),
            }
        }
        "bearer" => {
            let secret = decrypt_webhook_secret(store, cfg)?;
            let Some(auth_hdr) = headers.get("authorization") else {
                return Err((401, json!({ "ok": false, "error": "missing bearer token" })));
            };
            let mut split = auth_hdr.splitn(2, ' ');
            let scheme = split.next().unwrap_or("");
            let token = split.next().unwrap_or("").trim();
            if !scheme.eq_ignore_ascii_case("bearer")
                || token.is_empty()
                || !constant_time_eq(secret.as_slice(), token.as_bytes())
            {
                return Err((401, json!({ "ok": false, "error": "invalid bearer token" })));
            }
            Ok(None)
        }
        "header" => {
            let secret = decrypt_webhook_secret(store, cfg)?;
            let hdr_name = cfg
                .signature_header
                .as_deref()
                .unwrap_or("x-webhook-secret")
                .to_ascii_lowercase();
            let Some(hdr_val) = headers.get(&hdr_name) else {
                return Err((
                    401,
                    json!({ "ok": false, "error": "missing authentication header" }),
                ));
            };
            let candidate = if let Some(ref pfx) = cfg.signature_prefix {
                let Some(rest) = hdr_val.strip_prefix(pfx.as_str()) else {
                    return Err((
                        401,
                        json!({ "ok": false, "error": "invalid authentication header" }),
                    ));
                };
                rest
            } else {
                hdr_val.as_str()
            };
            if !constant_time_eq(secret.as_slice(), candidate.as_bytes()) {
                return Err((
                    401,
                    json!({ "ok": false, "error": "invalid authentication header" }),
                ));
            }
            Ok(None)
        }
        "none" => {
            let has_origin = headers
                .get("origin")
                .is_some_and(|v| !v.trim().is_empty());
            if has_origin {
                return Err((
                    403,
                    json!({ "ok": false, "error": "cross-origin unauthenticated webhook rejected" }),
                ));
            }
            if is_remote_or_proxied_webhook(is_loopback_peer, headers)
                && !cfg.allow_unauthenticated_remote
            {
                return Err((
                    403,
                    json!({ "ok": false, "error": "unauthenticated remote webhook rejected" }),
                ));
            }
            Ok(None)
        }
        _ => Err((403, json!({ "ok": false, "error": "unsupported webhook auth mode" }))),
    }
}

fn extract_header_replay_nonce(
    cfg: &WebhookConfig,
    headers: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some(ref hdr) = cfg.delivery_id_header {
        let key = hdr.to_ascii_lowercase();
        if let Some(v) = headers.get(&key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return Some(sanitize_nonce(v));
        }
    }
    for fallback_hdr in ["x-github-delivery", "x-request-id"] {
        if let Some(v) = headers
            .get(fallback_hdr)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(sanitize_nonce(v));
        }
    }
    if let Some(sig_raw) = headers.get("stripe-signature")
        && let Some(parsed) = parse_stripe_signature_header(sig_raw)
        && let Some(first_v1) = parsed.v1_hexes.first()
    {
        return Some(sanitize_nonce(&format!(
            "stripe:{}:{}",
            parsed.timestamp_str,
            first_v1.to_ascii_lowercase()
        )));
    }
    None
}

fn extract_replay_nonce(
    cfg: &WebhookConfig,
    headers: &BTreeMap<String, String>,
    sig_auth_nonce: Option<String>,
) -> Option<String> {
    // Signature-bound HMAC replay key ALWAYS takes priority over unsigned headers.
    if let Some(n) = sig_auth_nonce {
        return Some(sanitize_nonce(&n));
    }
    extract_header_replay_nonce(cfg, headers)
}

fn sanitize_nonce(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() <= 256 && !trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        trimmed.to_string()
    } else {
        format!("sha256:{}", sha256_hex(trimmed.as_bytes()))
    }
}

fn parse_webhook_payload(
    cfg: &WebhookConfig,
    headers: &BTreeMap<String, String>,
    raw_body: &[u8],
) -> Result<Value, (u16, Value)> {
    let ct = headers
        .get("content-type")
        .map(|s| s.to_ascii_lowercase());
    let is_json_ct = ct
        .as_deref()
        .is_some_and(|c| c.contains("application/json") || c.contains("+json"));
    let first_non_ws = raw_body
        .iter()
        .copied()
        .find(|b| !b.is_ascii_whitespace());
    let looks_like_json = matches!(first_non_ws, Some(b'{') | Some(b'['));

    if is_json_ct || looks_like_json {
        serde_json::from_slice::<Value>(raw_body).map_err(|_| {
            (
                400,
                json!({ "ok": false, "error": "invalid JSON payload" }),
            )
        })
    } else if cfg.allow_raw_body {
        let text = std::str::from_utf8(raw_body).map_err(|_| {
            (
                400,
                json!({ "ok": false, "error": "raw webhook body must be valid UTF-8" }),
            )
        })?;
        Ok(json!({ "raw": text }))
    } else {
        Err((
            400,
            json!({ "ok": false, "error": "expected JSON payload" }),
        ))
    }
}

fn validate_payload_schema(schema: &Value, payload: &Value) -> Result<(), Vec<String>> {
    let validator = jsonschema::draft202012::options()
        .with_pattern_options(jsonschema::PatternOptions::regex())
        .build(schema)
        .map_err(|e| vec![format!("invalid webhook payload_schema: {e}")])?;

    let errors: Vec<String> = validator
        .iter_errors(payload)
        .take(5)
        .map(|e| {
            let path = e.instance_path().to_string();
            let loc = if path.is_empty() { "/".to_string() } else { path };
            let msg = format!("{loc}: {e}");
            msg.chars().take(256).collect()
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[derive(Debug, Clone)]
struct PlannedEnqueue {
    target: MachineQueueRef,
    lane: Option<String>,
    job_type: String,
    priority: Option<i32>,
    idempotency_key: Option<String>,
    payload: Value,
    metadata: Value,
    route_name: Option<String>,
}

fn value_to_idempotency_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn derive_item_idempotency_key(
    cfg: &WebhookConfig,
    item: &Value,
    delivery_nonce: Option<&str>,
    item_idx: usize,
    route_name: Option<&str>,
) -> Result<Option<String>, String> {
    let raw = if let Some(ref field) = cfg.idempotency_field {
        if field.contains("{{") {
            let rendered = render_string_template(field, item)?;
            let t = rendered.trim();
            (!t.is_empty()).then(|| t.to_string())
        } else {
            extract_dot_path(item, field).and_then(value_to_idempotency_string)
        }
    } else if let Some(nonce) = delivery_nonce {
        match route_name {
            Some(rn) if !rn.is_empty() => Some(format!("{nonce}:{item_idx}:{rn}")),
            _ => Some(format!("{nonce}:{item_idx}")),
        }
    } else {
        None
    };

    Ok(raw.map(|k| sanitize_nonce(&k)))
}

fn plan_webhook_enqueues(
    cfg: &WebhookConfig,
    payload: Value,
    delivery_nonce: Option<&str>,
) -> Result<(Vec<PlannedEnqueue>, usize, bool), String> {
    let extracted = match cfg.extract_path {
        Some(ref ep) => extract_dot_path(&payload, ep).cloned().unwrap_or(Value::Null),
        None => payload,
    };

    let (items, truncated) = if cfg.split_array {
        match extracted {
            Value::Array(mut arr) => {
                let was_truncated = arr.len() > MAX_WEBHOOK_SPLIT_ITEMS;
                if was_truncated {
                    arr.truncate(MAX_WEBHOOK_SPLIT_ITEMS);
                }
                (arr, was_truncated)
            }
            other => (vec![other], false),
        }
    } else {
        (vec![extracted], false)
    };

    let default_target = match cfg.target_queue {
        Some(ref tq) => Some(parse_machine_queue_ref(tq)?),
        None => None,
    };

    let mut planned = Vec::new();
    let mut filtered_out = 0usize;

    for (idx, item) in items.into_iter().enumerate() {
        if let Some(ref filter) = cfg.filter
            && !eval_filter(filter, &item)?
        {
            filtered_out += 1;
            continue;
        }

        let transformed = if let Some(ref ts) = cfg.transform {
            apply_transform(ts, &item)?
        } else {
            item
        };

        if !cfg.routes.is_empty() {
            let matches = evaluate_routes(&cfg.routes, cfg.route_match_mode, &transformed)?;
            if matches.is_empty() {
                filtered_out += 1;
                continue;
            }
            for rm in matches {
                if rm.drop {
                    filtered_out += 1;
                    continue;
                }
                let Some(target) = rm.target_queue.or_else(|| default_target.clone()) else {
                    continue;
                };
                let job_type = rm
                    .job_type
                    .or_else(|| cfg.job_type.clone())
                    .unwrap_or_else(|| format!("webhook.{}", cfg.slug));
                let priority = rm.priority.or(cfg.priority);
                let idempotency_key = match rm.idempotency_key {
                    Some(k) => Some(sanitize_nonce(&k)),
                    None => derive_item_idempotency_key(
                        cfg,
                        &rm.payload,
                        delivery_nonce,
                        idx,
                        Some(&rm.rule_name),
                    )?,
                };
                let metadata = json!({
                    "source": "webhook",
                    "webhook_slug": cfg.slug,
                    "webhook_id": cfg.webhook_id,
                    "delivery_id": delivery_nonce,
                    "item_index": idx,
                    "route": rm.rule_name,
                });
                planned.push(PlannedEnqueue {
                    target,
                    lane: rm.target_lane,
                    job_type,
                    priority,
                    idempotency_key,
                    payload: rm.payload,
                    metadata,
                    route_name: Some(rm.rule_name),
                });
            }
        } else if let Some(ref target) = default_target {
            let job_type = cfg
                .job_type
                .clone()
                .unwrap_or_else(|| format!("webhook.{}", cfg.slug));
            let idempotency_key =
                derive_item_idempotency_key(cfg, &transformed, delivery_nonce, idx, None)?;
            let metadata = json!({
                "source": "webhook",
                "webhook_slug": cfg.slug,
                "webhook_id": cfg.webhook_id,
                "delivery_id": delivery_nonce,
                "item_index": idx,
            });
            planned.push(PlannedEnqueue {
                target: target.clone(),
                lane: None,
                job_type,
                priority: cfg.priority,
                idempotency_key,
                payload: transformed,
                metadata,
                route_name: None,
            });
        }
    }

    Ok((planned, filtered_out, truncated))
}

/// Shared inbound webhook processor used by both the live HTTP/1.1 listener and `test_webhook_synthetic`.
pub async fn process_webhook_request(
    runtime: &WebhookRuntime,
    slug: &str,
    headers: &BTreeMap<String, String>,
    raw_body: &[u8],
    is_loopback_peer: bool,
    skip_auth: bool,
) -> (u16, Value) {
    runtime.record_received();
    let res = process_webhook_request_inner(
        runtime,
        slug,
        headers,
        raw_body,
        is_loopback_peer,
        skip_auth,
    )
    .await;
    if (200..300).contains(&res.0) {
        runtime.record_accepted();
    } else {
        runtime.record_rejected();
    }
    res
}

async fn process_webhook_request_inner(
    runtime: &WebhookRuntime,
    slug: &str,
    headers: &BTreeMap<String, String>,
    raw_body: &[u8],
    is_loopback_peer: bool,
    skip_auth: bool,
) -> (u16, Value) {
    if !is_valid_webhook_slug_param(slug) {
        return (400, json!({ "ok": false, "error": "invalid webhook slug" }));
    }

    // 1. Lookup WebhookConfig (short lock; NEVER held across .await)
    let cfg = {
        let st = runtime.store.lock().unwrap();
        match st.get_webhook(slug) {
            Ok(c) => c,
            Err(StorageError::NotFound(_)) | Err(StorageError::InvalidInput(_)) => {
                return (404, json!({ "ok": false, "error": "webhook not found" }));
            }
            Err(_) => {
                return (500, json!({ "ok": false, "error": "internal error" }));
            }
        }
    };

    if !cfg.enabled {
        return (403, json!({ "ok": false, "error": "webhook disabled" }));
    }

    let eff_max_body = cfg.max_body_bytes.min(MAX_WEBHOOK_BODY_BYTES);
    if raw_body.len() > eff_max_body {
        return (413, json!({ "ok": false, "error": "payload too large" }));
    }

    let norm_headers = normalize_headers(headers);

    // 1b. Enforce local Mesh RBAC `adapters_expose` policy on inbound remote/proxied webhooks.
    if !skip_auth && is_remote_or_proxied_webhook(is_loopback_peer, &norm_headers) {
        let adapters_exposed = {
            runtime
                .store
                .lock()
                .unwrap()
                .get_mesh_policy()
                .map(|p| p.adapters_expose)
                .unwrap_or(false)
        };
        if !adapters_exposed {
            return (
                403,
                json!({
                    "ok": false,
                    "error": "Blocked by remote node Mesh RBAC policy (adapters_expose=off). Enable locally via: lattice policy set adapters_expose on",
                    "policy_key": "adapters_expose",
                }),
            );
        }
    }

    // 2. Authenticate on EXACT raw wire bytes before JSON parsing
    let sig_auth_nonce = if skip_auth {
        None
    } else {
        match verify_webhook_auth(
            &runtime.store,
            &cfg,
            &norm_headers,
            raw_body,
            is_loopback_peer,
        ) {
            Ok(nonce_opt) => nonce_opt,
            Err(err_resp) => return err_resp,
        }
    };

    // 3. Replay protection (signature-bound key ALWAYS checked before unsigned headers;
    //    only persisted to Fjall AFTER enqueue succeeds so transient 5xx never burns nonces).
    let header_nonce = extract_header_replay_nonce(&cfg, &norm_headers);
    let mut replay_nonces: Vec<String> = Vec::with_capacity(2);
    if let Some(ref sn) = sig_auth_nonce {
        replay_nonces.push(sanitize_nonce(sn));
    }
    if let Some(ref hn) = header_nonce
        && !replay_nonces.iter().any(|existing| existing == hn)
    {
        replay_nonces.push(hn.clone());
    }
    let delivery_nonce = replay_nonces.first().cloned();

    let _inflight_guard = match runtime.reserve_nonces(&cfg.slug, &replay_nonces) {
        Some(guard) => guard,
        None => {
            return (409, json!({ "ok": false, "error": "duplicate delivery" }));
        }
    };

    // 4. Parse payload & optional ReDoS-safe Draft 2020-12 JSON Schema validation
    let payload = match parse_webhook_payload(&cfg, &norm_headers, raw_body) {
        Ok(v) => v,
        Err(err_resp) => return err_resp,
    };

    if let Some(ref schema) = cfg.payload_schema
        && let Err(errors) = validate_payload_schema(schema, &payload)
    {
        return (
            422,
            json!({
                "ok": false,
                "error": "payload schema validation failed",
                "details": errors,
            }),
        );
    }

    // 5. Filter, extract/split, transform & conditional routing
    let (planned, filtered_out, truncated) =
        match plan_webhook_enqueues(&cfg, payload, delivery_nonce.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                return (
                    422,
                    json!({
                        "ok": false,
                        "error": format!("webhook pipeline error: {e}"),
                    }),
                );
            }
        };

    // 6. Enqueue via FederationClient (local fast path + remote peer spooling)
    let local_mid = { runtime.store.lock().unwrap().local_machine_id() };
    let mut enqueued = 0usize;
    let mut deduplicated = 0usize;
    let mut job_ids = Vec::with_capacity(planned.len());
    let mut should_notify_local = false;

    for plan in planned {
        let is_local_target = plan.target.machine.as_deref().is_none_or(|m| {
            m.eq_ignore_ascii_case("local") || m.eq_ignore_ascii_case(&local_mid)
        });
        let push_input = WorkQueuePushInput {
            queue: plan.target.queue.clone(),
            lane: plan.lane,
            job_type: Some(plan.job_type),
            payload: plan.payload,
            priority: plan.priority,
            delay_ms: None,
            ttl_ms: None,
            max_attempts: None,
            idempotency_key: plan.idempotency_key,
            origin_machine_id: None,
            metadata: plan.metadata,
        };

        match runtime
            .federation
            .push_queue_job(
                plan.target.machine.as_deref(),
                &plan.target.queue,
                push_input,
                true,
            )
            .await
        {
            Ok(outcome) => {
                if outcome.deduplicated {
                    deduplicated += 1;
                } else {
                    enqueued += 1;
                    if is_local_target || outcome.spooled_offline {
                        should_notify_local = true;
                    }
                }
                if !outcome.job_id.is_empty() {
                    job_ids.push(outcome.job_id);
                }
            }
            Err(e) => {
                let status = if e.contains("max_depth") || e.contains("capacity") {
                    503
                } else {
                    500
                };
                return (
                    status,
                    json!({
                        "ok": false,
                        "error": "failed to enqueue webhook job",
                        "enqueued": enqueued,
                        "filtered_out": filtered_out,
                        "deduplicated": deduplicated,
                        "job_ids": job_ids,
                    }),
                );
            }
        }
    }

    // 7. Commit replay nonces to Fjall ONLY AFTER enqueue succeeded!
    //    Signature-bound nonce is checked & recorded FIRST so mutating/forging unsigned
    //    headers on a replayed signed body NEVER records the forged header and ALWAYS returns 409.
    for nonce in &replay_nonces {
        let fresh = {
            let mut st = runtime.store.lock().unwrap();
            st.check_and_record_webhook_nonce(&cfg.slug, nonce, cfg.replay_ttl_secs)
        };
        match fresh {
            Ok(true) => {
                runtime.mark_nonce_committed(&cfg.slug, nonce, cfg.replay_ttl_secs);
            }
            Ok(false) => {
                runtime.mark_nonce_committed(&cfg.slug, nonce, cfg.replay_ttl_secs);
                return (409, json!({ "ok": false, "error": "duplicate delivery" }));
            }
            Err(_) => {
                return (500, json!({ "ok": false, "error": "replay check failed" }));
            }
        }
    }

    if should_notify_local {
        runtime.queue_notify.notify_waiters();
    }

    let mut resp = json!({
        "ok": true,
        "slug": cfg.slug,
        "enqueued": enqueued,
        "filtered_out": filtered_out,
        "deduplicated": deduplicated,
        "job_ids": job_ids,
    });
    if truncated && let Some(obj) = resp.as_object_mut() {
        obj.insert("truncated".into(), json!(true));
    }
    (202, resp)
}

/// Synthetic webhook test runner used by `webhook.test` RPC.
///
/// Validates schema, filter, extract/split, transform, and routing. When `dry_run == true`, returns
/// the planned enqueues without mutating storage, replay nonces, or runtime counters. When
/// `dry_run == false`, invokes `process_webhook_request` with `skip_auth = true` to enqueue live.
pub async fn test_webhook_synthetic(
    runtime: &WebhookRuntime,
    slug: &str,
    payload: Value,
    headers: BTreeMap<String, String>,
    dry_run: bool,
) -> Result<Value, String> {
    if !is_valid_webhook_slug_param(slug) {
        return Err(format!("invalid webhook slug '{slug}'"));
    }

    let mut norm_headers = normalize_headers(&headers);
    norm_headers
        .entry("content-type".to_string())
        .or_insert_with(|| "application/json".to_string());

    if !dry_run {
        let raw_body = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed to serialize synthetic webhook payload: {e}"))?;
        let (status, mut resp) =
            process_webhook_request(runtime, slug, &norm_headers, &raw_body, true, true).await;
        if status == 404 {
            return Err(format!("webhook '{slug}' not found"));
        }
        if let Some(obj) = resp.as_object_mut() {
            obj.insert("dry_run".into(), json!(false));
            obj.insert("status".into(), json!(status));
        }
        return Ok(resp);
    }

    let cfg = {
        let st = runtime.store.lock().unwrap();
        st.get_webhook(slug).map_err(|e| e.to_string())?
    };

    if let Some(ref schema) = cfg.payload_schema
        && let Err(errors) = validate_payload_schema(schema, &payload)
    {
        return Ok(json!({
            "ok": false,
            "dry_run": true,
            "status": 422,
            "slug": cfg.slug,
            "schema_valid": false,
            "errors": errors,
        }));
    }

    let delivery_nonce = extract_replay_nonce(&cfg, &norm_headers, None);
    let (planned, filtered_out, truncated) =
        plan_webhook_enqueues(&cfg, payload, delivery_nonce.as_deref())?;

    let planned_json: Vec<Value> = planned
        .into_iter()
        .map(|p| {
            json!({
                "target_machine": p.target.machine,
                "queue": p.target.queue,
                "job_type": p.job_type,
                "priority": p.priority,
                "idempotency_key": p.idempotency_key,
                "route": p.route_name,
                "payload": p.payload,
            })
        })
        .collect();

    Ok(json!({
        "ok": true,
        "dry_run": true,
        "status": 202,
        "slug": cfg.slug,
        "schema_valid": true,
        "would_enqueue": planned_json.len(),
        "filtered_out": filtered_out,
        "truncated": truncated,
        "planned_jobs": planned_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lattice_core::hmac_sha256_hex;
    use lattice_storage::{
        FilterExpr, FilterOp, FilterRule, RouteMatchMode, RouteRule, TransformSpec,
        VaultSecretWriteInput, WebhookUpsertInput,
    };

    fn make_test_runtime() -> (tempfile::TempDir, Arc<WebhookRuntime>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(dir.path()).unwrap()));
        let notify = Arc::new(Notify::new());
        let fed = FederationClient::new(Arc::clone(&store));
        let rt = Arc::new(WebhookRuntime::new(
            store,
            notify,
            fed,
            "127.0.0.1:0".parse().unwrap(),
        ));
        (dir, rt)
    }

    fn set_secret(rt: &WebhookRuntime, name: &str, value: &[u8]) {
        rt.store
            .lock()
            .unwrap()
            .vault_set_secret(&VaultSecretWriteInput {
                name: name.to_string(),
                kind: Some("webhook_secret".to_string()),
                description: "test webhook secret".to_string(),
                secret_bytes: Zeroizing::new(value.to_vec()),
            })
            .unwrap();
    }

    async fn raw_http_request(addr: SocketAddr, req_bytes: &[u8]) -> (u16, Value) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(req_bytes).await.unwrap();
        stream.flush().await.unwrap();
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.unwrap();
        let pos = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response should contain header separator");
        let head = String::from_utf8_lossy(&resp[..pos]);
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .expect("HTTP status code");
        let body: Value = serde_json::from_slice(&resp[pos + 4..]).unwrap_or_else(|_| json!({}));
        (status, body)
    }

    #[tokio::test]
    async fn webhook_github_hmac_sha256_accepts_valid_and_rejects_bad_sig() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"gh_super_secret_key_42";
        set_secret(&rt, "gh_secret", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "github-issues".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("github".into()),
                secret_name: Some("gh_secret".into()),
                target_queue: Some("gh-inbox".into()),
                job_type: Some("github.issue".into()),
                ..Default::default()
            })
            .unwrap();

        let raw_body = br#"{"action":"opened","issue":{"number":101,"title":"Fix bug"}}"#;
        let good_sig = format!("sha256={}", hmac_sha256_hex(secret, raw_body));

        // 1. Missing signature -> 401
        let mut h_missing = BTreeMap::new();
        h_missing.insert("Content-Type".into(), "application/json".into());
        let (st_missing, _) =
            process_webhook_request(&rt, "github-issues", &h_missing, raw_body, true, false).await;
        assert_eq!(st_missing, 401);

        // 2. Bad signature -> 401
        let mut h_bad = BTreeMap::new();
        h_bad.insert("Content-Type".into(), "application/json".into());
        h_bad.insert(
            "X-Hub-Signature-256".into(),
            format!("sha256={}", "0".repeat(64)),
        );
        let (st_bad, resp_bad) =
            process_webhook_request(&rt, "github-issues", &h_bad, raw_body, true, false).await;
        assert_eq!(st_bad, 401);
        assert!(!resp_bad.to_string().contains("gh_super_secret_key_42"));

        // 3. Valid signature over exact wire bytes -> 202 Accepted and enqueued
        let mut h_ok = BTreeMap::new();
        h_ok.insert("Content-Type".into(), "application/json".into());
        h_ok.insert("X-Hub-Signature-256".into(), good_sig);
        let (st_ok, resp_ok) =
            process_webhook_request(&rt, "github-issues", &h_ok, raw_body, false, false).await;
        assert_eq!(st_ok, 202, "expected 202, got {resp_ok}");
        assert_eq!(resp_ok["ok"], json!(true));
        assert_eq!(resp_ok["enqueued"], json!(1));
        assert_eq!(resp_ok["job_ids"].as_array().unwrap().len(), 1);

        let (jobs, total) = rt
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("gh-inbox", None, 0, 10)
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(jobs[0].job_type, "github.issue");
        assert_eq!(jobs[0].payload["issue"]["number"], json!(101));

        let status = rt.status();
        assert_eq!(status.total_received, 3);
        assert_eq!(status.total_accepted, 1);
        assert_eq!(status.total_rejected, 2);
    }

    #[tokio::test]
    async fn webhook_stripe_hmac_timestamp_skew_and_valid_signature() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"whsec_test_stripe_key";
        set_secret(&rt, "stripe_sec", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "stripe-billing".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("stripe".into()),
                secret_name: Some("stripe_sec".into()),
                max_skew_secs: Some(300),
                target_queue: Some("billing".into()),
                ..Default::default()
            })
            .unwrap();

        let raw_body = br#"{"id":"evt_123","type":"invoice.paid"}"#;
        let now = now_epoch_secs();

        // 1. Stale timestamp (> 300s skew) -> 401
        let stale_ts = now - 600;
        let stale_signed = format!("{stale_ts}.{}", std::str::from_utf8(raw_body).unwrap());
        let stale_sig = hmac_sha256_hex(secret, stale_signed.as_bytes());
        let mut h_stale = BTreeMap::new();
        h_stale.insert(
            "Stripe-Signature".into(),
            format!("t={stale_ts},v1={stale_sig}"),
        );
        let (st_stale, _) =
            process_webhook_request(&rt, "stripe-billing", &h_stale, raw_body, false, false).await;
        assert_eq!(st_stale, 401);

        // 2. Valid timestamp + multiple v1 signatures (key rotation) -> 202
        let signed = format!("{now}.{}", std::str::from_utf8(raw_body).unwrap());
        let good_v1 = hmac_sha256_hex(secret, signed.as_bytes());
        let mut h_ok = BTreeMap::new();
        h_ok.insert(
            "Stripe-Signature".into(),
            format!("t={now},v1={},v1={good_v1}", "a".repeat(64)),
        );
        let (st_ok, resp_ok) =
            process_webhook_request(&rt, "stripe-billing", &h_ok, raw_body, false, false).await;
        assert_eq!(st_ok, 202, "expected 202, got {resp_ok}");
        assert_eq!(resp_ok["enqueued"], json!(1));

        // 3. Replaying the exact same Stripe-Signature (same t + v1) -> 409 Conflict
        let (st_replay, resp_replay) =
            process_webhook_request(&rt, "stripe-billing", &h_ok, raw_body, false, false).await;
        assert_eq!(st_replay, 409, "expected 409 replay, got {resp_replay}");
        assert_eq!(resp_replay["error"], json!("duplicate delivery"));
    }

    #[tokio::test]
    async fn webhook_replay_nonce_rejects_duplicate_delivery_409() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"bearer_token_999";
        set_secret(&rt, "tok_sec", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "orders".into(),
                auth_mode: Some("bearer".into()),
                secret_name: Some("tok_sec".into()),
                delivery_id_header: Some("X-Delivery-Nonce".into()),
                replay_ttl_secs: Some(3600),
                target_queue: Some("orders-q".into()),
                ..Default::default()
            })
            .unwrap();

        let body = br#"{"order_id":"ord_1"}"#;
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer bearer_token_999".into());
        headers.insert("X-Delivery-Nonce".into(), "deliv-uuid-777".into());

        let (st1, r1) =
            process_webhook_request(&rt, "orders", &headers, body, false, false).await;
        assert_eq!(st1, 202, "first delivery should succeed: {r1}");
        assert_eq!(r1["enqueued"], json!(1));

        let (st2, r2) =
            process_webhook_request(&rt, "orders", &headers, body, false, false).await;
        assert_eq!(st2, 409, "duplicate delivery must return 409: {r2}");
        assert_eq!(r2["ok"], json!(false));
        assert_eq!(r2["error"], json!("duplicate delivery"));

        // Different nonce succeeds
        headers.insert("X-Delivery-Nonce".into(), "deliv-uuid-778".into());
        let (st3, r3) =
            process_webhook_request(&rt, "orders", &headers, body, false, false).await;
        assert_eq!(st3, 202, "fresh nonce should succeed: {r3}");
    }

    #[tokio::test]
    async fn webhook_json_schema_validation_rejects_invalid_422() {
        let (_dir, rt) = make_test_runtime();
        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "strict-events".into(),
                auth_mode: Some("none".into()),
                payload_schema: Some(json!({
                    "type": "object",
                    "required": ["ticket_id", "severity"],
                    "properties": {
                        "ticket_id": { "type": "string", "pattern": "^TKT-[0-9]+$" },
                        "severity": { "type": "string", "enum": ["low", "high", "critical"] }
                    },
                    "additionalProperties": false
                })),
                target_queue: Some("triage".into()),
                ..Default::default()
            })
            .unwrap();

        let headers = BTreeMap::new();

        // Invalid payload (bad pattern + missing severity) -> 422
        let bad_body = br#"{"ticket_id":"BAD-abc"}"#;
        let (st_bad, resp_bad) =
            process_webhook_request(&rt, "strict-events", &headers, bad_body, true, false).await;
        assert_eq!(st_bad, 422, "expected 422, got {resp_bad}");
        assert_eq!(resp_bad["ok"], json!(false));
        assert!(!resp_bad["details"].as_array().unwrap().is_empty());

        // Valid payload -> 202
        let ok_body = br#"{"ticket_id":"TKT-42","severity":"critical"}"#;
        let (st_ok, resp_ok) =
            process_webhook_request(&rt, "strict-events", &headers, ok_body, true, false).await;
        assert_eq!(st_ok, 202, "expected 202, got {resp_ok}");
        assert_eq!(resp_ok["enqueued"], json!(1));
    }

    #[tokio::test]
    async fn webhook_filter_transform_split_array_and_conditional_routing() {
        let (_dir, rt) = make_test_runtime();

        let mut rename = BTreeMap::new();
        rename.insert("sev".into(), "severity".into());
        let mut tpl_fields = BTreeMap::new();
        tpl_fields.insert("summary".into(), "[{{severity | upper}}] {{title | trim}}".into());

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "batch-alerts".into(),
                auth_mode: Some("none".into()),
                extract_path: Some("data.alerts".into()),
                split_array: Some(true),
                filter: Some(FilterExpr::Rule(FilterRule {
                    path: "active".into(),
                    op: FilterOp::Eq,
                    value: json!(true),
                    case_insensitive: false,
                })),
                transform: Some(TransformSpec {
                    rename,
                    template_fields: tpl_fields,
                    ..Default::default()
                }),
                route_match_mode: RouteMatchMode::First,
                routes: vec![
                    RouteRule {
                        name: "p0-route".into(),
                        when: Some(FilterExpr::Rule(FilterRule {
                            path: "severity".into(),
                            op: FilterOp::Eq,
                            value: json!("critical"),
                            case_insensitive: true,
                        })),
                        target_queue: Some("urgent-q".into()),
                        job_type: Some("alert.p0".into()),
                        priority: Some(50),
                        idempotency_template: Some("alert-{{id}}".into()),
                        ..Default::default()
                    },
                    RouteRule {
                        name: "default-route".into(),
                        when: None,
                        target_queue: Some("normal-q".into()),
                        job_type: Some("alert.std".into()),
                        priority: Some(5),
                        idempotency_template: Some("alert-{{id}}".into()),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        let payload = json!({
            "data": {
                "alerts": [
                    { "id": "a1", "active": true,  "sev": "critical", "title": " DB down " },
                    { "id": "a2", "active": false, "sev": "critical", "title": " Ignored " },
                    { "id": "a3", "active": true,  "sev": "low",      "title": " Disk 70% " }
                ]
            }
        });

        // 1. Dry-run via test_webhook_synthetic does not mutate queues
        let dry = test_webhook_synthetic(&rt, "batch-alerts", payload.clone(), BTreeMap::new(), true)
            .await
            .unwrap();
        assert_eq!(dry["dry_run"], json!(true));
        assert_eq!(dry["would_enqueue"], json!(2));
        assert_eq!(dry["filtered_out"], json!(1));
        assert_eq!(dry["planned_jobs"][0]["queue"], json!("urgent-q"));
        assert_eq!(
            dry["planned_jobs"][0]["payload"]["summary"],
            json!("[CRITICAL] DB down")
        );
        assert_eq!(dry["planned_jobs"][1]["queue"], json!("normal-q"));

        // 2. Live execution via test_webhook_synthetic (dry_run = false)
        let live =
            test_webhook_synthetic(&rt, "batch-alerts", payload.clone(), BTreeMap::new(), false)
                .await
                .unwrap();
        assert_eq!(live["status"], json!(202));
        assert_eq!(live["enqueued"], json!(2));
        assert_eq!(live["filtered_out"], json!(1));
        assert_eq!(live["deduplicated"], json!(0));

        let (urgent_jobs, _) = rt
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("urgent-q", None, 0, 10)
            .unwrap();
        assert_eq!(urgent_jobs.len(), 1);
        assert_eq!(urgent_jobs[0].priority, 50);
        assert_eq!(urgent_jobs[0].job_type, "alert.p0");
        assert_eq!(urgent_jobs[0].payload["summary"], json!("[CRITICAL] DB down"));

        let (normal_jobs, _) = rt
            .store
            .lock()
            .unwrap()
            .list_work_queue_jobs("normal-q", None, 0, 10)
            .unwrap();
        assert_eq!(normal_jobs.len(), 1);
        assert_eq!(normal_jobs[0].priority, 5);
        assert_eq!(normal_jobs[0].payload["summary"], json!("[LOW] Disk 70%"));

        // 3. Re-delivering with same idempotency_template deduplicates cleanly
        let dup = test_webhook_synthetic(&rt, "batch-alerts", payload, BTreeMap::new(), false)
            .await
            .unwrap();
        assert_eq!(dup["enqueued"], json!(0));
        assert_eq!(dup["deduplicated"], json!(2));
    }

    #[tokio::test]
    async fn webhook_none_auth_rejects_origin_and_proxied_headers_403() {
        let (_dir, rt) = make_test_runtime();
        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "local-dev".into(),
                auth_mode: Some("none".into()),
                allow_unauthenticated_remote: Some(false),
                target_queue: Some("dev-q".into()),
                ..Default::default()
            })
            .unwrap();

        let body = br#"{"hello":"world"}"#;

        // 1. Origin header on loopback -> 403 Forbidden (blocks browser CSRF)
        let mut h_origin = BTreeMap::new();
        h_origin.insert("Origin".into(), "https://evil.example".into());
        let (st1, _) =
            process_webhook_request(&rt, "local-dev", &h_origin, body, true, false).await;
        assert_eq!(st1, 403);

        // 2. X-Lattice-Webhook-Proxied: 1 on loopback -> 403 Forbidden
        let mut h_proxied = BTreeMap::new();
        h_proxied.insert("X-Lattice-Webhook-Proxied".into(), "1".into());
        let (st2, _) =
            process_webhook_request(&rt, "local-dev", &h_proxied, body, true, false).await;
        assert_eq!(st2, 403);

        // 3. Non-loopback peer -> 403 Forbidden
        let (st3, _) =
            process_webhook_request(&rt, "local-dev", &BTreeMap::new(), body, false, false).await;
        assert_eq!(st3, 403);

        // 4. Clean loopback request without Origin or Proxied -> 202 Accepted
        let (st4, r4) =
            process_webhook_request(&rt, "local-dev", &BTreeMap::new(), body, true, false).await;
        assert_eq!(st4, 202, "clean loopback none-auth should succeed: {r4}");
        assert_eq!(r4["enqueued"], json!(1));
    }

    #[tokio::test]
    async fn webhook_oversized_body_returns_413_and_health_returns_200() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(dir.path()).unwrap()));
        store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "ingest".into(),
                auth_mode: Some("none".into()),
                target_queue: Some("ingest-q".into()),
                ..Default::default()
            })
            .unwrap();

        let notify = Arc::new(Notify::new());
        let fed = FederationClient::new(Arc::clone(&store));
        let (tx, rx) = watch::channel(false);

        let (rt, handle) = spawn_webhook_ingest_server(
            store,
            notify,
            fed,
            Some(0),
            Some("127.0.0.1".into()),
            rx,
        )
        .await
        .unwrap();
        let addr = rt.bound_addr();

        // 1. GET /health -> 200 OK
        let health_req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        let (st_health, body_health) = raw_http_request(addr, health_req.as_bytes()).await;
        assert_eq!(st_health, 200);
        assert_eq!(body_health["ok"], json!(true));
        assert_eq!(body_health["service"], json!("lattice-webhook"));
        assert_eq!(body_health["port"], json!(addr.port()));

        // 2. Oversized Content-Length (> 2 MiB) -> 413 Payload Too Large
        let big_len = MAX_WEBHOOK_BODY_BYTES + 1;
        let oversized_req = format!(
            "POST /webhooks/ingest HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {big_len}\r\n\r\n"
        );
        let (st_big, body_big) = raw_http_request(addr, oversized_req.as_bytes()).await;
        assert_eq!(st_big, 413, "expected 413, got {body_big}");

        // 3. Conflicting duplicate Content-Length -> 400 Bad Request
        let conflict_req = format!(
            "POST /webhooks/ingest HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\n{{}}"
        );
        let (st_conf, _) = raw_http_request(addr, conflict_req.as_bytes()).await;
        assert_eq!(st_conf, 400);

        // 4. Chunked Transfer-Encoding live request -> 202 Accepted
        let chunked_req = format!(
            "POST /webhooks/ingest HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n9\r\n{{\"chunk\":\r\n2\r\n1}}\r\n0\r\n\r\n"
        );
        let (st_chunked, body_chunked) = raw_http_request(addr, chunked_req.as_bytes()).await;
        assert_eq!(st_chunked, 202, "expected 202 chunked, got {body_chunked}");
        assert_eq!(body_chunked["enqueued"], json!(1));

        // 5. Oversized headers (> 16 KiB) -> 431
        let huge_hdr = "X-Big: ".to_string() + &"a".repeat(MAX_WEBHOOK_HEADER_BYTES + 128);
        let hdr_req = format!(
            "POST /webhooks/ingest HTTP/1.1\r\nHost: {addr}\r\n{huge_hdr}\r\n\r\n"
        );
        let (st_431, _) = raw_http_request(addr, hdr_req.as_bytes()).await;
        assert_eq!(st_431, 431);

        let _ = tx.send(true);
        let _ = handle.await;
        assert!(!rt.status().enabled);
    }

    #[tokio::test]
    async fn webhook_base64_and_header_auth_and_privileged_port_rejection() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"my_b64_hmac_secret";
        set_secret(&rt, "b64_sec", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "b64-hook".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("base64".into()),
                secret_name: Some("b64_sec".into()),
                signature_header: Some("X-Custom-Hmac".into()),
                target_queue: Some("b64-q".into()),
                ..Default::default()
            })
            .unwrap();

        let raw_body = br#"{"msg":"base64-signed"}"#;
        let mac = hmac_sha256(secret, raw_body);
        let b64_sig = encode_base64_test(&mac);
        assert_eq!(decode_base64(&b64_sig).unwrap(), mac.to_vec());

        let mut hdrs = BTreeMap::new();
        hdrs.insert("X-Custom-Hmac".into(), b64_sig);
        let (st, resp) =
            process_webhook_request(&rt, "b64-hook", &hdrs, raw_body, false, false).await;
        assert_eq!(st, 202, "expected 202 base64 hmac, got {resp}");

        // Header auth mode
        set_secret(&rt, "hdr_sec", b"static_header_token_xyz");
        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "hdr-hook".into(),
                auth_mode: Some("header".into()),
                secret_name: Some("hdr_sec".into()),
                signature_header: Some("X-Api-Key".into()),
                target_queue: Some("hdr-q".into()),
                ..Default::default()
            })
            .unwrap();
        let mut bad_hdr = BTreeMap::new();
        bad_hdr.insert("X-Api-Key".into(), "wrong".into());
        let (st_h_bad, _) =
            process_webhook_request(&rt, "hdr-hook", &bad_hdr, raw_body, false, false).await;
        assert_eq!(st_h_bad, 401);
        let mut good_hdr = BTreeMap::new();
        good_hdr.insert("X-Api-Key".into(), "static_header_token_xyz".into());
        let (st_h_ok, _) =
            process_webhook_request(&rt, "hdr-hook", &good_hdr, raw_body, false, false).await;
        assert_eq!(st_h_ok, 202);

        // Port 22 and privileged port 80 must be rejected
        let (_tx, rx) = watch::channel(false);
        assert!(
            spawn_webhook_ingest_server(
                Arc::clone(&rt.store),
                Arc::clone(&rt.queue_notify),
                rt.federation.clone(),
                Some(22),
                None,
                rx.clone(),
            )
            .await
            .is_err()
        );
        assert!(
            spawn_webhook_ingest_server(
                Arc::clone(&rt.store),
                Arc::clone(&rt.queue_notify),
                rt.federation.clone(),
                Some(80),
                None,
                rx,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn webhook_stripe_replay_with_fresh_x_request_id_still_returns_409() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"whsec_stripe_replay_guard";
        set_secret(&rt, "stripe_replay_sec", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "stripe-replay".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("stripe".into()),
                secret_name: Some("stripe_replay_sec".into()),
                max_skew_secs: Some(300),
                target_queue: Some("billing-replay".into()),
                ..Default::default()
            })
            .unwrap();

        let raw_body = br#"{"id":"evt_replay_1","type":"charge.succeeded"}"#;
        let now = now_epoch_secs();
        let signed = format!("{now}.{}", std::str::from_utf8(raw_body).unwrap());
        let good_v1 = hmac_sha256_hex(secret, signed.as_bytes());
        let stripe_hdr = format!("t={now},v1={good_v1}");

        // 1. Initial valid delivery with an unsigned X-Request-Id -> 202
        let mut h1 = BTreeMap::new();
        h1.insert("Stripe-Signature".into(), stripe_hdr.clone());
        h1.insert("X-Request-Id".into(), "req-initial-001".into());
        let (st1, r1) =
            process_webhook_request(&rt, "stripe-replay", &h1, raw_body, false, false).await;
        assert_eq!(st1, 202, "initial Stripe delivery should succeed: {r1}");

        // 2. Replay exact same signed payload with a FRESH unsigned X-Request-Id -> STILL 409!
        let mut h2 = BTreeMap::new();
        h2.insert("Stripe-Signature".into(), stripe_hdr.clone());
        h2.insert("X-Request-Id".into(), "req-attacker-fresh-002".into());
        let (st2, r2) =
            process_webhook_request(&rt, "stripe-replay", &h2, raw_body, false, false).await;
        assert_eq!(
            st2, 409,
            "replayed Stripe webhook with fresh X-Request-Id MUST return 409 Conflict: {r2}"
        );
        assert_eq!(r2["error"], json!("duplicate delivery"));

        // 3. Replay with a FRESH unsigned X-GitHub-Delivery -> STILL 409!
        let mut h3 = BTreeMap::new();
        h3.insert("Stripe-Signature".into(), stripe_hdr);
        h3.insert("X-GitHub-Delivery".into(), "gh-attacker-fresh-003".into());
        let (st3, r3) =
            process_webhook_request(&rt, "stripe-replay", &h3, raw_body, false, false).await;
        assert_eq!(
            st3, 409,
            "replayed Stripe webhook with fresh X-GitHub-Delivery MUST return 409 Conflict: {r3}"
        );
    }

    #[tokio::test]
    async fn webhook_hex_and_base64_timestamped_hmac_replay_returns_409_even_with_fresh_x_request_id() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"hmac_ts_secret_key";
        set_secret(&rt, "hmac_ts_sec", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "hex-ts-hook".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("hex".into()),
                secret_name: Some("hmac_ts_sec".into()),
                timestamp_header: Some("X-Webhook-Timestamp".into()),
                max_skew_secs: Some(300),
                target_queue: Some("hex-q".into()),
                ..Default::default()
            })
            .unwrap();

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "b64-ts-hook".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("base64".into()),
                secret_name: Some("hmac_ts_sec".into()),
                timestamp_header: Some("X-Webhook-Timestamp".into()),
                max_skew_secs: Some(300),
                target_queue: Some("b64-q".into()),
                ..Default::default()
            })
            .unwrap();

        let raw_body = br#"{"event":"deploy"}"#;
        let now = now_epoch_secs();
        let signed = format!("{now}.{}", std::str::from_utf8(raw_body).unwrap());
        let hex_sig = hmac_sha256_hex(secret, signed.as_bytes());
        let b64_sig = encode_base64_test(&hmac_sha256(secret, signed.as_bytes()));

        // Hex mode: first delivery accepted, replay with fresh X-Request-Id & uppercase sig -> 409
        let mut h_hex_1 = BTreeMap::new();
        h_hex_1.insert("X-Webhook-Timestamp".into(), now.to_string());
        h_hex_1.insert("X-Webhook-Signature".into(), format!("sha256={hex_sig}"));
        h_hex_1.insert("X-Request-Id".into(), "req-hex-1".into());
        let (st1, r1) =
            process_webhook_request(&rt, "hex-ts-hook", &h_hex_1, raw_body, false, false).await;
        assert_eq!(st1, 202, "first hex delivery should succeed: {r1}");

        let mut h_hex_2 = BTreeMap::new();
        h_hex_2.insert("X-Webhook-Timestamp".into(), now.to_string());
        h_hex_2.insert("X-Webhook-Signature".into(), hex_sig.to_ascii_uppercase());
        h_hex_2.insert("X-Request-Id".into(), "req-hex-attacker-2".into());
        let (st2, r2) =
            process_webhook_request(&rt, "hex-ts-hook", &h_hex_2, raw_body, false, false).await;
        assert_eq!(st2, 409, "replayed timestamped hex HMAC must return 409: {r2}");

        // Base64 mode: first delivery accepted, replay with fresh X-Request-Id -> 409
        let mut h_b64_1 = BTreeMap::new();
        h_b64_1.insert("X-Webhook-Timestamp".into(), now.to_string());
        h_b64_1.insert("X-Webhook-Signature".into(), b64_sig.clone());
        h_b64_1.insert("X-Request-Id".into(), "req-b64-1".into());
        let (st3, r3) =
            process_webhook_request(&rt, "b64-ts-hook", &h_b64_1, raw_body, false, false).await;
        assert_eq!(st3, 202, "first base64 delivery should succeed: {r3}");

        let mut h_b64_2 = BTreeMap::new();
        h_b64_2.insert("X-Webhook-Timestamp".into(), now.to_string());
        h_b64_2.insert("X-Webhook-Signature".into(), b64_sig);
        h_b64_2.insert("X-Request-Id".into(), "req-b64-attacker-2".into());
        let (st4, r4) =
            process_webhook_request(&rt, "b64-ts-hook", &h_b64_2, raw_body, false, false).await;
        assert_eq!(st4, 409, "replayed timestamped base64 HMAC must return 409: {r4}");
    }

    #[tokio::test]
    async fn webhook_mesh_policy_adapters_expose_off_blocks_remote_and_proxied_allows_local() {
        let (_dir, rt) = make_test_runtime();
        set_secret(&rt, "rbac_bearer_sec", b"super_secret_token_42");
        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "mesh-rbac-hook".into(),
                auth_mode: Some("bearer".into()),
                secret_name: Some("rbac_bearer_sec".into()),
                target_queue: Some("rbac-q".into()),
                ..Default::default()
            })
            .unwrap();

        // Turn adapters_expose OFF in local Mesh RBAC policy
        {
            let st = rt.store.lock().unwrap();
            let mut pol = st.get_mesh_policy().unwrap();
            pol.set_feature("adapters_expose", false).unwrap();
            st.set_mesh_policy(&pol).unwrap();
        }

        let raw_body = br#"{"event":"remote_ping"}"#;
        let mut auth_hdrs = BTreeMap::new();
        auth_hdrs.insert("Authorization".into(), "Bearer super_secret_token_42".into());

        // 1. Proxied delivery on loopback (X-Lattice-Webhook-Proxied: 1) -> 403
        let mut h_proxied = auth_hdrs.clone();
        h_proxied.insert("X-Lattice-Webhook-Proxied".into(), "1".into());
        let (st_proxied, r_proxied) =
            process_webhook_request(&rt, "mesh-rbac-hook", &h_proxied, raw_body, true, false).await;
        assert_eq!(st_proxied, 403, "proxied webhook must be blocked: {r_proxied}");
        assert_eq!(r_proxied["policy_key"], json!("adapters_expose"));

        // 2. Mesh peer header on loopback (X-Lattice-Mesh-Peer) -> 403
        let mut h_peer = auth_hdrs.clone();
        h_peer.insert("X-Lattice-Mesh-Peer".into(), "peer-aws-1".into());
        let (st_peer, r_peer) =
            process_webhook_request(&rt, "mesh-rbac-hook", &h_peer, raw_body, true, false).await;
        assert_eq!(st_peer, 403, "mesh-peer webhook must be blocked: {r_peer}");
        assert_eq!(r_peer["policy_key"], json!("adapters_expose"));

        // 3. Mesh remote header on loopback (X-Lattice-Mesh-Remote: 1) -> 403
        let mut h_remote_hdr = auth_hdrs.clone();
        h_remote_hdr.insert("X-Lattice-Mesh-Remote".into(), "1".into());
        let (st_rh, r_rh) =
            process_webhook_request(&rt, "mesh-rbac-hook", &h_remote_hdr, raw_body, true, false)
                .await;
        assert_eq!(st_rh, 403, "mesh-remote header webhook must be blocked: {r_rh}");
        assert_eq!(r_rh["policy_key"], json!("adapters_expose"));

        // 4. Non-loopback peer -> 403
        let (st_non_loopback, r_nl) =
            process_webhook_request(&rt, "mesh-rbac-hook", &auth_hdrs, raw_body, false, false)
                .await;
        assert_eq!(
            st_non_loopback, 403,
            "non-loopback webhook must be blocked: {r_nl}"
        );
        assert_eq!(r_nl["policy_key"], json!("adapters_expose"));

        // 5. Direct local loopback call (no remote/proxied headers) STILL works -> 202
        let (st_local, r_local) =
            process_webhook_request(&rt, "mesh-rbac-hook", &auth_hdrs, raw_body, true, false).await;
        assert_eq!(st_local, 202, "local loopback webhook must still work: {r_local}");
        assert_eq!(r_local["enqueued"], json!(1));

        // 6. Synthetic local test (skip_auth=true) STILL works -> ok
        let synth = test_webhook_synthetic(
            &rt,
            "mesh-rbac-hook",
            json!({"event": "synthetic_local"}),
            BTreeMap::new(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(synth["ok"], json!(true));
        assert_eq!(synth["enqueued"], json!(1));

        // 7. Re-enabling adapters_expose restores proxied & non-loopback deliveries -> 202
        {
            let st = rt.store.lock().unwrap();
            let mut pol = st.get_mesh_policy().unwrap();
            pol.set_feature("adapters_expose", true).unwrap();
            st.set_mesh_policy(&pol).unwrap();
        }
        let (st_restored, r_restored) =
            process_webhook_request(&rt, "mesh-rbac-hook", &h_proxied, raw_body, true, false).await;
        assert_eq!(
            st_restored, 202,
            "re-enabled adapters_expose must allow proxied webhook: {r_restored}"
        );
    }

    #[tokio::test]
    async fn webhook_github_hmac_replay_with_mutated_or_omitted_delivery_header_returns_409() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"gh-replay-key-123";
        set_secret(&rt, "sec_gh_key", secret);

        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "sec-gh-replay".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("github".into()),
                secret_name: Some("sec_gh_key".into()),
                signature_header: Some("X-Hub-Signature-256".into()),
                delivery_id_header: Some("X-GitHub-Delivery".into()),
                target_queue: Some("gh-replay-q".into()),
                ..Default::default()
            })
            .unwrap();

        let body = br#"{"event":"push","ref":"main"}"#;
        let sig = format!("sha256={}", hmac_sha256_hex(secret, body));

        // 1. Initial valid GitHub delivery -> 202
        let mut h1 = BTreeMap::new();
        h1.insert("Content-Type".into(), "application/json".into());
        h1.insert("X-Hub-Signature-256".into(), sig.clone());
        h1.insert("X-GitHub-Delivery".into(), "d-1".into());
        let (st1, r1) =
            process_webhook_request(&rt, "sec-gh-replay", &h1, body, true, false).await;
        assert_eq!(st1, 202, "initial delivery should succeed: {r1}");

        // 2. Replay exact same signed body with MUTATED X-GitHub-Delivery -> 409 Conflict
        let mut h2 = BTreeMap::new();
        h2.insert("Content-Type".into(), "application/json".into());
        h2.insert("X-Hub-Signature-256".into(), sig.clone());
        h2.insert("X-GitHub-Delivery".into(), "d-forged-2".into());
        let (st2, r2) =
            process_webhook_request(&rt, "sec-gh-replay", &h2, body, true, false).await;
        assert_eq!(
            st2, 409,
            "replayed github HMAC with mutated X-GitHub-Delivery MUST return 409: {r2}"
        );

        // 3. Replay exact same signed body with OMITTED X-GitHub-Delivery -> 409 Conflict
        let mut h3 = BTreeMap::new();
        h3.insert("Content-Type".into(), "application/json".into());
        h3.insert("X-Hub-Signature-256".into(), sig);
        let (st3, r3) =
            process_webhook_request(&rt, "sec-gh-replay", &h3, body, true, false).await;
        assert_eq!(
            st3, 409,
            "replayed github HMAC with omitted X-GitHub-Delivery MUST return 409: {r3}"
        );

        // 4. Forged header `d-forged-2` was NOT burned by the rejected replay:
        //    a genuinely NEW signed body using `d-forged-2` still succeeds -> 202
        let body2 = br#"{"event":"push","ref":"release"}"#;
        let sig2 = format!("sha256={}", hmac_sha256_hex(secret, body2));
        let mut h4 = BTreeMap::new();
        h4.insert("Content-Type".into(), "application/json".into());
        h4.insert("X-Hub-Signature-256".into(), sig2);
        h4.insert("X-GitHub-Delivery".into(), "d-forged-2".into());
        let (st4, r4) =
            process_webhook_request(&rt, "sec-gh-replay", &h4, body2, true, false).await;
        assert_eq!(
            st4, 202,
            "unburned header from rejected replay should still work for a new signed body: {r4}"
        );
    }

    #[tokio::test]
    async fn webhook_transient_503_enqueue_failure_does_not_burn_replay_nonce() {
        let (_dir, rt) = make_test_runtime();
        let secret = b"transient-503-key";
        set_secret(&rt, "t503_sec", secret);

        // Create a queue with max_depth = 1 and fill it so next enqueue returns 503
        {
            let mut st = rt.store.lock().unwrap();
            st.create_work_queue(&lattice_storage::WorkQueueCreateInput {
                name: "tight-q".into(),
                max_depth: Some(1),
                ..Default::default()
            })
            .unwrap();
            st.push_work_queue_job(&WorkQueuePushInput {
                queue: "tight-q".into(),
                payload: json!({"blocker": true}),
                ..Default::default()
            })
            .unwrap();
            st.upsert_webhook(&WebhookUpsertInput {
                slug: "retry-hook".into(),
                auth_mode: Some("hmac_sha256".into()),
                auth_format: Some("github".into()),
                secret_name: Some("t503_sec".into()),
                delivery_id_header: Some("X-GitHub-Delivery".into()),
                target_queue: Some("tight-q".into()),
                ..Default::default()
            })
            .unwrap();
        }

        let body = br#"{"event":"retry_me"}"#;
        let sig = format!("sha256={}", hmac_sha256_hex(secret, body));
        let mut hdrs = BTreeMap::new();
        hdrs.insert("X-Hub-Signature-256".into(), sig);
        hdrs.insert("X-GitHub-Delivery".into(), "deliv-retry-1".into());

        // 1. Queue is full -> 503 Service Unavailable (must NOT burn nonce!)
        let (st1, r1) =
            process_webhook_request(&rt, "retry-hook", &hdrs, body, true, false).await;
        assert_eq!(st1, 503, "expected 503 when queue is at max_depth: {r1}");

        // 2. Drain queue, then retry exact same signed request -> 202 Accepted!
        rt.store
            .lock()
            .unwrap()
            .purge_work_queue("tight-q", None)
            .unwrap();
        let (st2, r2) =
            process_webhook_request(&rt, "retry-hook", &hdrs, body, true, false).await;
        assert_eq!(
            st2, 202,
            "retry after transient 503 must succeed (nonce not burned): {r2}"
        );

        // 3. Subsequent replay after 202 MUST return 409 Conflict
        let (st3, _) =
            process_webhook_request(&rt, "retry-hook", &hdrs, body, true, false).await;
        assert_eq!(st3, 409);
    }

    #[tokio::test]
    async fn webhook_none_auth_blocks_xff_forwarded_real_ip_and_mixed_case_proxied_403() {
        let (_dir, rt) = make_test_runtime();
        rt.store
            .lock()
            .unwrap()
            .upsert_webhook(&WebhookUpsertInput {
                slug: "sec-none-remote".into(),
                auth_mode: Some("none".into()),
                allow_unauthenticated_remote: Some(false),
                target_queue: Some("none-q".into()),
                ..Default::default()
            })
            .unwrap();

        let body = br#"{"probe":true}"#;
        for (hdr_name, hdr_val) in [
            ("X-Forwarded-For", "203.0.113.55"),
            ("Forwarded", "for=203.0.113.55"),
            ("CF-Connecting-IP", "203.0.113.55"),
            ("X-Real-IP", "203.0.113.55"),
            ("X-Lattice-Webhook-Proxied", "True"),
            ("X-Lattice-Webhook-Proxied", "on"),
            ("X-Lattice-Mesh-Peer", "peer-remote"),
            ("X-Lattice-Mesh-Remote", "True"),
        ] {
            let mut h = BTreeMap::new();
            h.insert(hdr_name.into(), hdr_val.into());
            let (st, resp) =
                process_webhook_request(&rt, "sec-none-remote", &h, body, true, false).await;
            assert_eq!(
                st, 403,
                "auth_mode=none MUST reject {hdr_name}: {hdr_val} with 403, got {st} ({resp})"
            );
        }
    }

    fn encode_base64_test(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0];
            let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }
}
