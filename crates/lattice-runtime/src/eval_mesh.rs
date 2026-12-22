use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lattice_storage::queue_store::WorkQueuePullOptions;
use lattice_storage::{
    Storage, TraceEnvelope, WorkQueueJob, WorkQueuePushInput, is_internal_eval_judge_span,
    reconstruct_trace_envelopes,
};
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use uuid::Uuid;

// ── 1. Compact Progress Push Events ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalProgressEvent {
    pub event: String,
    pub eval_run_id: String,
    pub status: String,
    pub evaluated_items: usize,
    pub total_items: usize,
    pub passed_items: usize,
    pub failed_items: usize,
    pub flagged_items: usize,
    pub pass_rate: f64,
    pub total_cost_usd: f64,
    pub peer_status: Value,
}

pub fn new_progress_bus() -> broadcast::Sender<EvalProgressEvent> {
    let (tx, _) = broadcast::channel(256);
    tx
}

// ── 2. Per-Provider Token-Bucket Rate Limiter & Jittered Backoff ──

#[derive(Clone, Default)]
pub struct ProviderRateLimiter {
    /// Per-provider next-allowed instant so concurrent workers space out bursts cleanly.
    next_slot: Arc<Mutex<HashMap<String, Instant>>>,
}

impl ProviderRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires a rate-limit permit for `provider` (no-op for `mock`).
    pub async fn acquire(&self, provider: &str) {
        let p = provider.trim().to_ascii_lowercase();
        if p.is_empty() || p == "mock" {
            return;
        }
        let spacing = match p.as_str() {
            "anthropic" | "claude" => Duration::from_millis(120),
            "openai" | "codex" => Duration::from_millis(80),
            "grok" => Duration::from_millis(120),
            _ => Duration::from_millis(60),
        };
        let wait_until = {
            let mut map = self.next_slot.lock().unwrap();
            let now = Instant::now();
            let slot = map.entry(p).or_insert(now);
            let assigned = if *slot > now { *slot } else { now };
            *slot = assigned + spacing;
            assigned
        };
        let now = Instant::now();
        if wait_until > now {
            tokio::time::sleep(wait_until - now).await;
        }
    }
}

/// Computes exponential backoff (ms) with deterministic-range jitter for 429/5xx retries.
pub fn backoff_ms_with_jitter(attempt: u32) -> u64 {
    let base = 250u64.saturating_mul(1u64 << attempt.min(5));
    let jitter_seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(17);
    let jitter = jitter_seed % (base / 2).max(50);
    (base + jitter).min(10_000)
}

// ── 3. Parallelized Multi-Machine Scatter-Gather Trace Collector (K-Way Heap Merge) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerEndpoint {
    pub machine_id: String,
    pub machine_name: String,
    /// Host:port (e.g. `127.0.0.1:3478`)
    pub addr: String,
    /// Path (e.g. `/api/rpc?machine=laptop`)
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerFetchStatus {
    pub machine_id: String,
    pub machine_name: String,
    /// `"ok"` | `"timeout"` | `"offline"` | `"error"`
    pub status: String,
    pub span_count: usize,
    pub latency_ms: i64,
    pub clock_offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MultiMachineTraceQuery {
    pub target_machines: Option<Vec<String>>,
    pub explicit_peers: Vec<PeerEndpoint>,
    pub harness: Option<String>,
    pub seat_id: Option<String>,
    pub query: Option<String>,
    pub limit: usize,
    pub per_peer_timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct MultiMachineCollectResult {
    pub spans: Vec<Value>,
    pub envelopes: Vec<TraceEnvelope>,
    pub peer_status: Vec<PeerFetchStatus>,
}

struct PeerStreamBatch {
    status: PeerFetchStatus,
    /// Spans sorted descending by clock-adjusted `started_at`
    spans: Vec<Value>,
}

/// Heap node for `O(N log M)` K-way descending merge across M peer streams.
struct KWayEntry {
    sort_key: String,
    stream_idx: usize,
    item_idx: usize,
}

impl PartialEq for KWayEntry {
    fn eq(&self, other: &Self) -> bool {
        self.sort_key == other.sort_key
            && self.stream_idx == other.stream_idx
            && self.item_idx == other.item_idx
    }
}
impl Eq for KWayEntry {}
impl PartialOrd for KWayEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for KWayEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sort_key
            .cmp(&other.sort_key)
            .then_with(|| other.stream_idx.cmp(&self.stream_idx))
            .then_with(|| other.item_idx.cmp(&self.item_idx))
    }
}

fn kway_merge_streams(streams: Vec<Vec<Value>>, limit: usize) -> Vec<Value> {
    let mut heap = BinaryHeap::new();
    for (s_idx, vec) in streams.iter().enumerate() {
        if let Some(first) = vec.first() {
            heap.push(KWayEntry {
                sort_key: first["started_at"].as_str().unwrap_or("").to_string(),
                stream_idx: s_idx,
                item_idx: 0,
            });
        }
    }
    let mut merged = Vec::with_capacity(limit.min(4096));
    while let Some(top) = heap.pop() {
        merged.push(streams[top.stream_idx][top.item_idx].clone());
        if merged.len() >= limit {
            break;
        }
        let next_idx = top.item_idx + 1;
        if next_idx < streams[top.stream_idx].len() {
            heap.push(KWayEntry {
                sort_key: streams[top.stream_idx][next_idx]["started_at"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                stream_idx: top.stream_idx,
                item_idx: next_idx,
            });
        }
    }
    merged
}

const MAX_MESH_RESPONSE_BYTES: usize = 32 * 1024 * 1024; // 32 MiB cap against peer OOM DoS
const MAX_FAN_IN_CONCURRENCY: usize = 16;

fn is_valid_machine_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_rpc_method(method: &str) -> bool {
    !method.is_empty()
        && method.len() <= 128
        && !method.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

fn parse_addr_scheme(addr: &str) -> Result<(bool, bool, &str), (String, String)> {
    if let Some(rest) = addr.strip_prefix("https://") {
        if rest.is_empty() || rest.contains('/') {
            return Err(("error".to_string(), "invalid https peer addr".to_string()));
        }
        Ok((true, false, rest))
    } else if let Some(rest) = addr.strip_prefix("http://") {
        if rest.is_empty() || rest.contains('/') {
            return Err(("error".to_string(), "invalid http peer addr".to_string()));
        }
        Ok((false, true, rest))
    } else {
        if addr.is_empty() || addr.contains('/') {
            return Err(("error".to_string(), "invalid peer addr".to_string()));
        }
        Ok((false, false, addr))
    }
}

fn server_name_for_host_port(host_port: &str) -> Result<ServerName<'static>, String> {
    let host = if let Some(stripped) = host_port.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        host_port
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(host_port)
    };
    if host.is_empty()
        || host == "127.0.0.1"
        || host == "::1"
        || host.eq_ignore_ascii_case("localhost")
    {
        return ServerName::try_from("localhost")
            .map_err(|e| format!("invalid TLS ServerName: {e}"));
    }
    ServerName::try_from(host.to_string())
        .or_else(|_| ServerName::try_from("localhost"))
        .map_err(|e| format!("invalid TLS ServerName: {e}"))
}

fn decode_chunked_body(raw: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel_crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            return Err("malformed chunked HTTP response: missing chunk-size CRLF".to_string());
        };
        let line_str = std::str::from_utf8(&raw[pos..pos + rel_crlf])
            .map_err(|_| "malformed chunked HTTP response: non-UTF8 chunk size".to_string())?;
        let size_hex = line_str.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() || size_hex.len() > 16 {
            return Err("malformed chunked HTTP response: invalid chunk size".to_string());
        }
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .map_err(|_| format!("malformed chunked HTTP response: invalid hex '{size_hex}'"))?;
        pos += rel_crlf + 2;

        if chunk_len == 0 {
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return Err(format!(
                "chunked HTTP response exceeded {max_bytes} byte limit"
            ));
        }
        if pos.saturating_add(chunk_len).saturating_add(2) > raw.len() {
            return Err("malformed chunked HTTP response: truncated chunk payload".to_string());
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if &raw[pos..pos + 2] != b"\r\n" {
            return Err(
                "malformed chunked HTTP response: missing trailing CRLF after chunk".to_string(),
            );
        }
        pos += 2;
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedTransport {
    connect_host_port: String,
    use_tls: bool,
    is_local_hub: bool,
}

fn is_hub_proxy_path(path: &str) -> bool {
    if path == "/api/machines" || path.starts_with("/api/machines?") {
        return true;
    }
    path.split_once('?')
        .map(|(_, query)| {
            query
                .split('&')
                .any(|kv| kv.starts_with("machine=") && kv.len() > "machine=".len())
        })
        .unwrap_or(false)
}

fn resolve_transport_with(
    addr: &str,
    runtime_dir: &Path,
    web_port: u16,
    env_enabled: bool,
    env_required: bool,
) -> Result<ResolvedTransport, (String, String)> {
    let (explicit_https, explicit_http, host_port) = parse_addr_scheme(addr)?;
    let disc = lattice_ipc::tls::load_mtls_discovery(runtime_dir);
    let disc_required = disc.as_ref().is_some_and(|d| d.required);
    let mtls_port = disc
        .as_ref()
        .filter(|d| d.enabled)
        .and_then(|d| d.web_mtls_port)
        .filter(|&p| p > 0);
    let is_local_hub_port = |hp: &str, p: u16| -> bool {
        hp == format!("127.0.0.1:{p}")
            || hp.eq_ignore_ascii_case(&format!("localhost:{p}"))
            || hp == format!("[::1]:{p}")
    };
    let is_local_hub = is_local_hub_port(host_port, web_port)
        || mtls_port.is_some_and(|p| is_local_hub_port(host_port, p));

    if explicit_https {
        return Ok(ResolvedTransport {
            connect_host_port: host_port.to_string(),
            use_tls: true,
            is_local_hub,
        });
    }

    // Fail-closed when mTLS is required by env or local Hub discovery manifest.
    if env_required || (disc_required && is_local_hub) {
        if !explicit_http
            && is_local_hub
            && let Some(p) = mtls_port
        {
            return Ok(ResolvedTransport {
                connect_host_port: format!("127.0.0.1:{p}"),
                use_tls: true,
                is_local_hub: true,
            });
        }
        return Err((
            "error".to_string(),
            "mTLS is required; refusing plaintext HTTP connection".to_string(),
        ));
    }

    if !explicit_http
        && is_local_hub
        && let Some(p) = mtls_port
    {
        if env_enabled || is_local_hub_port(host_port, p) {
            return Ok(ResolvedTransport {
                connect_host_port: format!("127.0.0.1:{p}"),
                use_tls: true,
                is_local_hub: true,
            });
        }
    }

    if env_enabled && is_local_hub && mtls_port.is_none() {
        return Err((
            "error".to_string(),
            "LATTICE_MTLS=1 is set, but web_mtls_port is not advertised in mtls.json".to_string(),
        ));
    }

    Ok(ResolvedTransport {
        connect_host_port: host_port.to_string(),
        use_tls: false,
        is_local_hub,
    })
}

fn resolve_local_hub_addr_with(
    runtime_dir: &Path,
    web_port: u16,
    env_enabled: bool,
    env_required: bool,
    tls_dir_override: Option<&Path>,
) -> Result<String, String> {
    let disc = lattice_ipc::tls::load_mtls_discovery(runtime_dir);
    let disc_required = disc.as_ref().is_some_and(|d| d.required);
    let mtls_port = disc
        .as_ref()
        .filter(|d| d.enabled)
        .and_then(|d| d.web_mtls_port)
        .filter(|&p| p > 0);

    if env_required || disc_required {
        let Some(p) = mtls_port else {
            return Err(
                "mTLS is required, but web_mtls_port is not advertised in mtls.json".to_string(),
            );
        };
        // Verify client certs can be loaded before advertising/attempting hub connection.
        let _ = lattice_ipc::tls::load_client_pem_triplet(tls_dir_override, "cli")?;
        return Ok(format!("https://127.0.0.1:{p}"));
    }

    if env_enabled {
        let Some(p) = mtls_port else {
            return Err(
                "LATTICE_MTLS=1 is set, but web_mtls_port is not advertised in mtls.json"
                    .to_string(),
            );
        };
        return Ok(format!("https://127.0.0.1:{p}"));
    }

    if let Some(p) = mtls_port
        && lattice_ipc::tls::load_client_pem_triplet(tls_dir_override, "cli").is_ok()
    {
        return Ok(format!("https://127.0.0.1:{p}"));
    }

    Ok(format!("127.0.0.1:{web_port}"))
}

fn local_mesh_peer_id() -> String {
    let raw = std::env::var("LATTICE_MACHINE_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(lattice_core::system_hostname)
        .unwrap_or_else(|| "local".to_string());
    let sanitized: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(128)
        .collect();
    if sanitized.is_empty() {
        "local".to_string()
    } else {
        sanitized
    }
}

async fn exchange_http_json<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host_header: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    local_start_ms: i64,
    send_mesh_peer_header: bool,
) -> Result<(u16, Value, i64), (String, String)> {
    let payload = body
        .map(|b| serde_json::to_vec(b).unwrap_or_default())
        .unwrap_or_default();
    let mesh_peer_hdr = if send_mesh_peer_header {
        format!("X-Lattice-Mesh-Peer: {}\r\n", local_mesh_peer_id())
    } else {
        String::new()
    };
    let req = if method == "POST" {
        format!(
            "POST {path} HTTP/1.1\r\nHost: {host_header}\r\n{mesh_peer_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
    } else {
        format!(
            "GET {path} HTTP/1.1\r\nHost: {host_header}\r\n{mesh_peer_hdr}Connection: close\r\n\r\n"
        )
    };
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| ("error".to_string(), e.to_string()))?;
    if !payload.is_empty() {
        stream
            .write_all(&payload)
            .await
            .map_err(|e| ("error".to_string(), e.to_string()))?;
    }
    stream
        .flush()
        .await
        .map_err(|e| ("error".to_string(), e.to_string()))?;

    let mut raw = Vec::new();
    stream
        .take((MAX_MESH_RESPONSE_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .await
        .map_err(|e| ("error".to_string(), e.to_string()))?;
    if raw.len() > MAX_MESH_RESPONSE_BYTES {
        return Err((
            "error".to_string(),
            format!("peer HTTP response exceeded {MAX_MESH_RESPONSE_BYTES} byte limit"),
        ));
    }

    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(("error".to_string(), "malformed HTTP response".to_string()));
    };
    let hdr_str = String::from_utf8_lossy(&raw[..pos]);
    let mut lines = hdr_str.lines();
    let status_code = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(500);

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let key = name.trim();
        let val = value.trim();
        if key.eq_ignore_ascii_case("transfer-encoding") {
            if val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
            {
                is_chunked = true;
            }
        } else if key.eq_ignore_ascii_case("content-length") {
            let parsed_len = val.parse::<usize>().map_err(|_| {
                (
                    "error".to_string(),
                    "malformed Content-Length header".to_string(),
                )
            })?;
            if parsed_len > MAX_MESH_RESPONSE_BYTES {
                return Err((
                    "error".to_string(),
                    format!("peer Content-Length exceeded {MAX_MESH_RESPONSE_BYTES} byte limit"),
                ));
            }
            if let Some(prev) = content_length
                && prev != parsed_len
            {
                return Err((
                    "error".to_string(),
                    "conflicting Content-Length headers rejected".to_string(),
                ));
            }
            content_length = Some(parsed_len);
        }
    }

    let raw_body = &raw[pos + 4..];
    let decoded_owned: Vec<u8>;
    let body_bytes: &[u8] = if is_chunked {
        decoded_owned = decode_chunked_body(raw_body, MAX_MESH_RESPONSE_BYTES)
            .map_err(|e| ("error".to_string(), e))?;
        &decoded_owned
    } else if let Some(cl) = content_length {
        if raw_body.len() < cl {
            return Err((
                "error".to_string(),
                format!("truncated HTTP response body ({} < {cl} bytes)", raw_body.len()),
            ));
        }
        &raw_body[..cl]
    } else {
        raw_body
    };

    let parsed: Value = if body_bytes.is_empty() {
        json!({})
    } else if (200..300).contains(&status_code) {
        serde_json::from_slice(body_bytes).map_err(|e| {
            (
                "error".to_string(),
                format!("invalid JSON in peer HTTP response: {e}"),
            )
        })?
    } else {
        serde_json::from_slice(body_bytes).unwrap_or_else(|_| json!({}))
    };

    let local_end_ms = now_epoch_ms();
    let rtt_mid_ms = (local_start_ms + local_end_ms) / 2;
    let clock_offset_ms = parsed
        .get("server_time_ms")
        .and_then(|v| v.as_i64())
        .map(|srv| srv - rtt_mid_ms)
        .unwrap_or(0);
    Ok((status_code, parsed, clock_offset_ms))
}

type FileStamp = (Option<SystemTime>, u64);

struct CachedMtlsClientEntry {
    ca_path: PathBuf,
    cert_path: PathBuf,
    key_path: PathBuf,
    ca_stamp: FileStamp,
    cert_stamp: FileStamp,
    key_stamp: FileStamp,
    pqc_required: bool,
    config: Arc<rustls::ClientConfig>,
}

const MAX_FEDERATION_MTLS_CACHE_ENTRIES: usize = 64;
static FEDERATION_MTLS_CONFIG_CACHE: OnceLock<
    Mutex<HashMap<(PathBuf, String), CachedMtlsClientEntry>>,
> = OnceLock::new();

fn non_empty_tls_env(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

fn resolve_client_pem_paths(
    tls_dir: &Path,
    role_stem: &str,
) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let ca_path = non_empty_tls_env("LATTICE_TLS_CA").unwrap_or_else(|| tls_dir.join("ca.crt"));
    let env_cert = non_empty_tls_env("LATTICE_TLS_CERT");
    let env_key = non_empty_tls_env("LATTICE_TLS_KEY");
    let (cert_path, key_path) = match (env_cert, env_key) {
        (Some(c), Some(k)) => (c, k),
        (Some(c), None) => (c, tls_dir.join(format!("{role_stem}.key"))),
        (None, Some(k)) => (tls_dir.join(format!("{role_stem}.crt")), k),
        (None, None) => {
            let mut candidates: Vec<&str> = Vec::with_capacity(3);
            if !role_stem.is_empty() {
                candidates.push(role_stem);
            }
            if !candidates.contains(&"cli") {
                candidates.push("cli");
            }
            if !candidates.contains(&"ui") {
                candidates.push("ui");
            }
            candidates.into_iter().find_map(|stem| {
                let c = tls_dir.join(format!("{stem}.crt"));
                let k = tls_dir.join(format!("{stem}.key"));
                if c.exists() && k.exists() {
                    Some((c, k))
                } else {
                    None
                }
            })?
        }
    };
    Some((ca_path, cert_path, key_path))
}

fn regular_file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    Some((meta.modified().ok(), meta.len()))
}

fn cached_mtls_client_config(
    tls_dir_override: Option<&Path>,
    role: &str,
) -> Result<Arc<rustls::ClientConfig>, (String, String)> {
    let tls_dir = tls_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(lattice_ipc::tls::default_tls_dir);
    let pqc_required = lattice_ipc::tls::pqc_env_required();
    let resolved_paths = resolve_client_pem_paths(&tls_dir, role);
    let stamps = resolved_paths.as_ref().and_then(|(ca, cert, key)| {
        Some((
            regular_file_stamp(ca)?,
            regular_file_stamp(cert)?,
            regular_file_stamp(key)?,
        ))
    });

    let cache_key = (tls_dir.clone(), role.to_string());
    let cache = FEDERATION_MTLS_CONFIG_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let (Some((ca_p, cert_p, key_p)), Some((ca_s, cert_s, key_s))) = (&resolved_paths, &stamps)
        && let Ok(guard) = cache.lock()
        && let Some(entry) = guard.get(&cache_key)
        && entry.ca_path == *ca_p
        && entry.cert_path == *cert_p
        && entry.key_path == *key_p
        && entry.ca_stamp == *ca_s
        && entry.cert_stamp == *cert_s
        && entry.key_stamp == *key_s
        && entry.pqc_required == pqc_required
    {
        return Ok(Arc::clone(&entry.config));
    }

    let (ca_pem, cert_pem, key_pem) =
        lattice_ipc::tls::load_client_pem_triplet(tls_dir_override, role)
            .map_err(|e| ("error".to_string(), format!("mTLS client PEM error: {e}")))?;
    let tls_cfg = lattice_ipc::tls::build_mtls_client_config(&ca_pem, &cert_pem, &key_pem)
        .map_err(|e| ("error".to_string(), format!("mTLS client config error: {e}")))?;

    if let (Some((ca_p, cert_p, key_p)), Some((ca_s, cert_s, key_s))) = (resolved_paths, stamps)
        && let Ok(mut guard) = cache.lock()
    {
        if guard.len() >= MAX_FEDERATION_MTLS_CACHE_ENTRIES && !guard.contains_key(&cache_key) {
            guard.clear();
        }
        guard.insert(
            cache_key,
            CachedMtlsClientEntry {
                ca_path: ca_p,
                cert_path: cert_p,
                key_path: key_p,
                ca_stamp: ca_s,
                cert_stamp: cert_s,
                key_stamp: key_s,
                pqc_required,
                config: Arc::clone(&tls_cfg),
            },
        );
    }

    Ok(tls_cfg)
}

#[allow(clippy::too_many_arguments)]
async fn http_json_request_with_context(
    addr: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
    runtime_dir: &Path,
    web_port: u16,
    env_enabled: bool,
    env_required: bool,
    tls_dir_override: Option<&Path>,
    send_mesh_peer_header: bool,
) -> Result<(u16, Value, i64), (String, String)> {
    if addr.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || !path.starts_with('/')
    {
        return Err((
            "error".to_string(),
            "invalid peer addr or HTTP request path (CRLF/whitespace rejected)".to_string(),
        ));
    }

    let transport = resolve_transport_with(addr, runtime_dir, web_port, env_enabled, env_required)?;
    // Never stamp X-Lattice-Mesh-Peer on requests targeting the local Hub loopback listener;
    // the local Hub treats X-Lattice-Mesh-Peer as an inbound remote peer and stamps it itself
    // on the outbound Tailcat/SSH hop to remote peers.
    let effective_mesh_peer_header = send_mesh_peer_header && !transport.is_local_hub;
    let local_start_ms = now_epoch_ms();
    let tls_dir_owned = tls_dir_override.map(Path::to_path_buf);

    let fut = async move {
        if transport.use_tls {
            let tls_cfg = cached_mtls_client_config(tls_dir_owned.as_deref(), "cli")?;
            let server_name = server_name_for_host_port(&transport.connect_host_port)
                .map_err(|e| ("error".to_string(), e))?;
            let tcp = TcpStream::connect(&transport.connect_host_port)
                .await
                .map_err(|e| ("offline".to_string(), e.to_string()))?;
            let _ = tcp.set_nodelay(true);
            let connector = TlsConnector::from(tls_cfg);
            let mut tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| ("error".to_string(), format!("mTLS handshake failed: {e}")))?;
            exchange_http_json(
                &mut tls_stream,
                &transport.connect_host_port,
                method,
                path,
                body,
                local_start_ms,
                effective_mesh_peer_header,
            )
            .await
        } else {
            let mut tcp = TcpStream::connect(&transport.connect_host_port)
                .await
                .map_err(|e| ("offline".to_string(), e.to_string()))?;
            let _ = tcp.set_nodelay(true);
            exchange_http_json(
                &mut tcp,
                &transport.connect_host_port,
                method,
                path,
                body,
                local_start_ms,
                effective_mesh_peer_header,
            )
            .await
        }
    };

    tokio::time::timeout(Duration::from_millis(timeout_ms.max(100)), fut)
        .await
        .map_err(|_| {
            (
                "timeout".to_string(),
                format!("timed out after {timeout_ms}ms"),
            )
        })?
}

/// Pure-Tokio HTTP/1.1 JSON helper for local Hub calls (`GET /api/machines`,
/// `POST /api/rpc?machine=<peer>`). Explicitly omits `X-Lattice-Mesh-Peer` so the local Hub
/// treats the caller as local and stamps `X-Lattice-Mesh-Peer` itself on the outbound hop.
async fn http_json_request_local_hub(
    addr: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<(u16, Value, i64), (String, String)> {
    let runtime_dir = lattice_ipc::default_runtime_dir();
    let web_port = std::env::var("LATTICE_WEB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(3478);
    let env_enabled = lattice_ipc::tls::mtls_env_enabled();
    let env_required = lattice_ipc::tls::mtls_env_required();
    http_json_request_with_context(
        addr,
        method,
        path,
        body,
        timeout_ms,
        &runtime_dir,
        web_port,
        env_enabled,
        env_required,
        None,
        false,
    )
    .await
}

/// Pure-Tokio HTTP/1.1 JSON helper for dialing a remote peer endpoint directly.
/// Stamps `X-Lattice-Mesh-Peer` with this node's machine ID (unless resolved to local Hub).
async fn http_json_request_direct_peer(
    addr: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<(u16, Value, i64), (String, String)> {
    let runtime_dir = lattice_ipc::default_runtime_dir();
    let web_port = std::env::var("LATTICE_WEB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(3478);
    let env_enabled = lattice_ipc::tls::mtls_env_enabled();
    let env_required = lattice_ipc::tls::mtls_env_required();
    http_json_request_with_context(
        addr,
        method,
        path,
        body,
        timeout_ms,
        &runtime_dir,
        web_port,
        env_enabled,
        env_required,
        None,
        true,
    )
    .await
}

/// Minimal pure-Tokio HTTP/1.1 JSON helper (supports `Content-Length`, `Transfer-Encoding: chunked`,
/// and optional strict TLS 1.3 mTLS with fail-closed enforcement when required).
/// Automatically omits `X-Lattice-Mesh-Peer` for local Hub paths (`/api/machines` and
/// `/api/rpc?machine=<peer>`) and stamps it only when dialing a remote peer directly.
async fn http_json_request(
    addr: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_ms: u64,
) -> Result<(u16, Value, i64), (String, String)> {
    if is_hub_proxy_path(path) {
        http_json_request_local_hub(addr, method, path, body, timeout_ms).await
    } else {
        http_json_request_direct_peer(addr, method, path, body, timeout_ms).await
    }
}

async fn rpc_peer_typed(
    peer: &PeerEndpoint,
    method: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<(Value, i64), (String, String)> {
    if !is_valid_machine_slug(&peer.machine_id) {
        return Err((
            "error".to_string(),
            format!("invalid peer machine_id '{}'", peer.machine_id),
        ));
    }
    if !is_valid_rpc_method(method) {
        return Err((
            "error".to_string(),
            format!("invalid JSON-RPC method '{method}'"),
        ));
    }
    if peer.addr.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || peer.path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || !peer.path.starts_with('/')
    {
        return Err((
            "error".to_string(),
            "invalid peer addr or path (CRLF/whitespace rejected)".to_string(),
        ));
    }

    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let (status_code, val, clock_offset_ms) =
        http_json_request(&peer.addr, "POST", &peer.path, Some(&rpc_body), timeout_ms).await?;

    if !(200..300).contains(&status_code) {
        let msg = val
            .get("error")
            .and_then(|e| e.get("message").and_then(|m| m.as_str()).or_else(|| e.as_str()))
            .map(|s| format!("HTTP {status_code}: {s}"))
            .unwrap_or_else(|| format!("HTTP {status_code}"));
        return Err(("error".to_string(), msg));
    }

    if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
        let msg = if let Some(obj) = err_val.as_object() {
            let code = obj.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000);
            let text = obj
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown RPC error");
            format!("RPC error {code}: {text}")
        } else {
            format!("RPC error: {err_val}")
        };
        return Err(("error".to_string(), msg));
    }

    if let Some(result) = val.get("result") {
        return Ok((result.clone(), clock_offset_ms));
    }
    if val.get("jsonrpc").is_some() {
        return Err((
            "error".to_string(),
            "malformed JSON-RPC response: missing result field".to_string(),
        ));
    }
    Ok((val, clock_offset_ms))
}

#[derive(Debug, Clone)]
pub struct RemoteRpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 call to a remote Lattice peer that preserves the remote daemon's exact JSON-RPC
/// error `code`, `message`, and `data` (e.g., `policy_key` on RBAC denials).
pub async fn rpc_peer_passthrough(
    peer: &PeerEndpoint,
    method: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<(Value, i64), RemoteRpcError> {
    if !is_valid_machine_slug(&peer.machine_id) {
        return Err(RemoteRpcError {
            code: -32602,
            message: format!("invalid peer machine_id '{}'", peer.machine_id),
            data: None,
        });
    }
    if !is_valid_rpc_method(method) {
        return Err(RemoteRpcError {
            code: -32602,
            message: format!("invalid JSON-RPC method '{method}'"),
            data: None,
        });
    }
    if peer.addr.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || peer.path.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || !peer.path.starts_with('/')
    {
        return Err(RemoteRpcError {
            code: -32602,
            message: "invalid peer addr or path (CRLF/whitespace rejected)".to_string(),
            data: None,
        });
    }

    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    });
    let (status_code, val, clock_offset_ms) =
        http_json_request(&peer.addr, "POST", &peer.path, Some(&rpc_body), timeout_ms)
            .await
            .map_err(|(kind, msg)| RemoteRpcError {
                code: -32004,
                message: format!("{kind}: {msg}"),
                data: None,
            })?;

    if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
        if let Some(obj) = err_val.as_object() {
            return Err(RemoteRpcError {
                code: obj.get("code").and_then(|c| c.as_i64()).unwrap_or(-32000),
                message: obj
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("remote RPC error")
                    .to_string(),
                data: obj.get("data").cloned().filter(|v| !v.is_null()),
            });
        }
        return Err(RemoteRpcError {
            code: -32000,
            message: format!("RPC error: {err_val}"),
            data: None,
        });
    }

    if !(200..300).contains(&status_code) {
        return Err(RemoteRpcError {
            code: if status_code == 403 { -32002 } else { -32004 },
            message: format!("HTTP {status_code}"),
            data: None,
        });
    }

    if let Some(result) = val.get("result") {
        return Ok((result.clone(), clock_offset_ms));
    }
    if val.get("jsonrpc").is_some() {
        return Err(RemoteRpcError {
            code: -32603,
            message: "malformed JSON-RPC response: missing result field".to_string(),
            data: None,
        });
    }
    Ok((val, clock_offset_ms))
}

/// Hardened JSON-RPC 2.0 client call to a remote Lattice peer over HTTP/1.1 (supporting both
/// `Content-Length` and `Transfer-Encoding: chunked`) or strict TLS 1.3 mTLS.
pub async fn rpc_peer(
    peer: &PeerEndpoint,
    method: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<(Value, i64 /* clock_offset_ms */), String> {
    rpc_peer_typed(peer, method, params, timeout_ms)
        .await
        .map_err(|(kind, msg)| format!("{kind}: {msg}"))
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Discovers connected remote peer machines from the local Lattice Hub API (if running).
/// Automatically uses TLS 1.3 mTLS against `web_mtls_port` when mTLS is active, and fails closed
/// without downgrading when `LATTICE_MTLS_REQUIRED=1` or `mtls.json` marks `required: true`.
pub async fn discover_hub_peer_machines() -> Vec<PeerEndpoint> {
    if std::env::var("LATTICE_NO_HUB_DISCOVERY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
    {
        return Vec::new();
    }
    let web_port = std::env::var("LATTICE_WEB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(3478);
    if web_port == 0 {
        return Vec::new();
    }
    static PEER_CACHE: std::sync::OnceLock<
        std::sync::Mutex<Option<(std::time::Instant, Vec<PeerEndpoint>)>>,
    > = std::sync::OnceLock::new();
    let cache = PEER_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ts, ref cached)) = *guard
        && ts.elapsed() < std::time::Duration::from_secs(3)
    {
        return cached.clone();
    }
    let runtime_dir = lattice_ipc::default_runtime_dir();
    let env_enabled = lattice_ipc::tls::mtls_env_enabled();
    let env_required = lattice_ipc::tls::mtls_env_required();
    let Ok(addr) = resolve_local_hub_addr_with(
        &runtime_dir,
        web_port,
        env_enabled,
        env_required,
        None,
    ) else {
        return Vec::new();
    };
    let prev_known_good: Option<Vec<PeerEndpoint>> = cache.lock().ok().and_then(|guard| {
        guard.as_ref().and_then(|(ts, cached)| {
            if !cached.is_empty() && ts.elapsed() < std::time::Duration::from_secs(120) {
                Some(cached.clone())
            } else {
                None
            }
        })
    });
    let Ok((200, val, _)) =
        http_json_request_local_hub(&addr, "GET", "/api/machines", None, 2000).await
    else {
        // Never poison PEER_CACHE with an empty list on a transient hub timeout/hiccup;
        // preserve the last known-good peer list so cross-machine mesh RPCs stay online.
        if let Some(prev) = prev_known_good {
            return prev;
        }
        return Vec::new();
    };
    let arr = val
        .get("machines")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array());
    let Some(list) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for m in list {
        let id = m["id"].as_str().unwrap_or("").trim();
        if !is_valid_machine_slug(id) || id == "local" || m["local"].as_bool() == Some(true) {
            continue;
        }
        let name = m["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(id);
        out.push(PeerEndpoint {
            machine_id: id.to_string(),
            machine_name: name.to_string(),
            addr: addr.clone(),
            path: format!("/api/rpc?machine={id}"),
        });
    }
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), out.clone()));
    }
    out
}

/// Multi-machine parallel scatter-gather trace collector using `JoinSet` + bounded `mpsc`
/// backpressure channel + `O(N log M)` K-way merge + per-peer timeouts & partial failure reporting.
pub struct MultiMachineTraceCollector {
    store: Arc<Mutex<Storage>>,
}

impl MultiMachineTraceCollector {
    pub fn new(store: Arc<Mutex<Storage>>) -> Self {
        Self { store }
    }

    pub async fn collect(&self, q: MultiMachineTraceQuery) -> MultiMachineCollectResult {
        let per_peer_timeout = if q.per_peer_timeout_ms == 0 {
            3000
        } else {
            q.per_peer_timeout_ms.clamp(200, 30_000)
        };
        let limit = if q.limit == 0 {
            500
        } else {
            q.limit.clamp(1, 4000)
        };

        let local_mid = { self.store.lock().unwrap().local_machine_id() };
        let wants_machine = |id: &str, name: &str| -> bool {
            let Some(ref filter) = q.target_machines else {
                return true;
            };
            if filter.is_empty()
                || filter
                    .iter()
                    .any(|f| f.eq_ignore_ascii_case("all") || f == "*")
            {
                return true;
            }
            filter.iter().any(|f| {
                f.eq_ignore_ascii_case(id)
                    || f.eq_ignore_ascii_case(name)
                    || (f.eq_ignore_ascii_case("local") && id == local_mid)
            })
        };

        let mut peers = q.explicit_peers.clone();
        if peers.is_empty() && q.target_machines.as_deref() != Some(&["local".to_string()]) {
            peers = discover_hub_peer_machines().await;
        }
        peers.retain(|p| wants_machine(&p.machine_id, &p.machine_name));

        // Bounded backpressure channel (capacity 16) prevents OOM on large multi-machine imports!
        let (tx, mut rx) = mpsc::channel::<PeerStreamBatch>(16);
        let mut join_set: JoinSet<()> = JoinSet::new();

        // 1. Local machine Fjall read — offloaded to `spawn_blocking` so Tokio workers never block!
        if wants_machine("local", &local_mid) {
            let store_clone = { self.store.lock().unwrap().concurrent_handle() };
            let tx_local = tx.clone();
            let harness = q.harness.clone();
            let seat_id = q.seat_id.clone();
            let query = q.query.clone();
            let local_mid_c = local_mid.clone();

            join_set.spawn(async move {
                let t0 = Instant::now();
                let res = tokio::task::spawn_blocking(move || {
                    store_clone.list_traces_filtered(
                        None,
                        None,
                        harness.as_deref(),
                        seat_id.as_deref(),
                        None,
                        None,
                        None,
                        query.as_deref(),
                        limit,
                    )
                })
                .await;

                let lat_ms = t0.elapsed().as_millis() as i64;
                let batch = match res {
                    Ok(Ok((rows, _))) => {
                        let mut spans: Vec<Value> = rows
                            .into_iter()
                            .filter(|r| !is_internal_eval_judge_span(r))
                            .map(|mut r| {
                                if let Some(obj) = r.as_object_mut() {
                                    obj.entry("origin_machine_id".to_string())
                                        .or_insert_with(|| json!(local_mid_c));
                                    obj.entry("origin_machine_name".to_string())
                                        .or_insert_with(|| json!(local_mid_c));
                                }
                                r
                            })
                            .collect();
                        spans.sort_by(|a, b| {
                            b["started_at"]
                                .as_str()
                                .unwrap_or("")
                                .cmp(a["started_at"].as_str().unwrap_or(""))
                        });
                        let cnt = spans.len();
                        PeerStreamBatch {
                            status: PeerFetchStatus {
                                machine_id: local_mid_c.clone(),
                                machine_name: local_mid_c,
                                status: "ok".to_string(),
                                span_count: cnt,
                                latency_ms: lat_ms,
                                clock_offset_ms: 0,
                                error: None,
                            },
                            spans,
                        }
                    }
                    Ok(Err(e)) => PeerStreamBatch {
                        status: PeerFetchStatus {
                            machine_id: local_mid_c.clone(),
                            machine_name: local_mid_c,
                            status: "error".to_string(),
                            span_count: 0,
                            latency_ms: lat_ms,
                            clock_offset_ms: 0,
                            error: Some(e.to_string()),
                        },
                        spans: Vec::new(),
                    },
                    Err(e) => PeerStreamBatch {
                        status: PeerFetchStatus {
                            machine_id: local_mid_c.clone(),
                            machine_name: local_mid_c,
                            status: "error".to_string(),
                            span_count: 0,
                            latency_ms: lat_ms,
                            clock_offset_ms: 0,
                            error: Some(e.to_string()),
                        },
                        spans: Vec::new(),
                    },
                };
                let _ = tx_local.send(batch).await;
            });
        }

        // 2. Fan-out concurrently to every remote peer over Tailcat/SSH/HTTP RPC channels
        for peer in peers {
            let tx_peer = tx.clone();
            let harness = q.harness.clone();
            let seat_id = q.seat_id.clone();
            let query = q.query.clone();

            join_set.spawn(async move {
                let t0 = Instant::now();
                let rpc_body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "trace.list",
                    "params": {
                        "harness": harness,
                        "seat_id": seat_id,
                        "query": query,
                        "limit": limit,
                    }
                });
                let batch = match http_json_request(
                    &peer.addr,
                    "POST",
                    &peer.path,
                    Some(&rpc_body),
                    per_peer_timeout,
                )
                .await
                {
                    Ok((200, val, clock_offset_ms)) => {
                        let lat_ms = t0.elapsed().as_millis() as i64;
                        let raw_spans = val["result"]["traces"]
                            .as_array()
                            .or_else(|| val["traces"].as_array())
                            .cloned()
                            .unwrap_or_default();
                        let mut spans: Vec<Value> = raw_spans
                            .into_iter()
                            .filter(|r| !is_internal_eval_judge_span(r))
                            .map(|mut r| {
                                if let Some(obj) = r.as_object_mut() {
                                    obj.insert(
                                        "origin_machine_id".to_string(),
                                        json!(peer.machine_id),
                                    );
                                    obj.insert(
                                        "origin_machine_name".to_string(),
                                        json!(peer.machine_name),
                                    );
                                    obj.insert(
                                        "clock_offset_ms".to_string(),
                                        json!(clock_offset_ms),
                                    );
                                }
                                r
                            })
                            .collect();
                        spans.sort_by(|a, b| {
                            b["started_at"]
                                .as_str()
                                .unwrap_or("")
                                .cmp(a["started_at"].as_str().unwrap_or(""))
                        });
                        let cnt = spans.len();
                        PeerStreamBatch {
                            status: PeerFetchStatus {
                                machine_id: peer.machine_id,
                                machine_name: peer.machine_name,
                                status: "ok".to_string(),
                                span_count: cnt,
                                latency_ms: lat_ms,
                                clock_offset_ms,
                                error: None,
                            },
                            spans,
                        }
                    }
                    Ok((code, _, clock_offset_ms)) => PeerStreamBatch {
                        status: PeerFetchStatus {
                            machine_id: peer.machine_id,
                            machine_name: peer.machine_name,
                            status: "error".to_string(),
                            span_count: 0,
                            latency_ms: t0.elapsed().as_millis() as i64,
                            clock_offset_ms,
                            error: Some(format!("HTTP {code}")),
                        },
                        spans: Vec::new(),
                    },
                    Err((status_kind, err_msg)) => PeerStreamBatch {
                        status: PeerFetchStatus {
                            machine_id: peer.machine_id,
                            machine_name: peer.machine_name,
                            status: status_kind,
                            span_count: 0,
                            latency_ms: t0.elapsed().as_millis() as i64,
                            clock_offset_ms: 0,
                            error: Some(err_msg),
                        },
                        spans: Vec::new(),
                    },
                };
                let _ = tx_peer.send(batch).await;
            });
        }
        drop(tx);

        // 3. Gather all peer streams & run O(N log M) K-way heap merge
        let mut peer_status = Vec::new();
        let mut streams = Vec::new();
        while let Some(batch) = rx.recv().await {
            peer_status.push(batch.status);
            if !batch.spans.is_empty() {
                streams.push(batch.spans);
            }
        }
        while join_set.join_next().await.is_some() {}

        let merged_spans = kway_merge_streams(streams, limit);
        let envelopes = reconstruct_trace_envelopes(&merged_spans, &local_mid, &local_mid);

        MultiMachineCollectResult {
            spans: merged_spans,
            envelopes,
            peer_status,
        }
    }
}


/// Parallel multi-machine scatter-gather overview of all built-in work queues across `local`
/// and every connected Tailcat/SSH peer, with per-peer timeout & partial-failure resilience.
pub async fn collect_multimachine_queue_overview(
    store: Arc<Mutex<Storage>>,
    target_machines: Option<Vec<String>>,
    explicit_peers: Vec<PeerEndpoint>,
    per_peer_timeout_ms: u64,
) -> Value {
    let timeout_ms = if per_peer_timeout_ms == 0 {
        3000
    } else {
        per_peer_timeout_ms.clamp(200, 30_000)
    };
    let local_mid = { store.lock().unwrap().local_machine_id() };
    let wants = |id: &str, name: &str| -> bool {
        let Some(ref filter) = target_machines else {
            return true;
        };
        if filter.is_empty()
            || filter
                .iter()
                .any(|f| f.eq_ignore_ascii_case("all") || f == "*")
        {
            return true;
        }
        filter.iter().any(|f| {
            f.eq_ignore_ascii_case(id)
                || f.eq_ignore_ascii_case(name)
                || (f.eq_ignore_ascii_case("local") && id == local_mid)
        })
    };

    let mut peers = explicit_peers;
    if peers.is_empty() && target_machines.as_deref() != Some(&["local".to_string()]) {
        peers = discover_hub_peer_machines().await;
    }
    peers.retain(|p| wants(&p.machine_id, &p.machine_name));

    let mut js: JoinSet<(Value, Vec<Value>)> = JoinSet::new();

    // Local Fjall scan offloaded via spawn_blocking
    if wants("local", &local_mid) {
        let st_h = { store.lock().unwrap().concurrent_handle() };
        let lmid = local_mid.clone();
        js.spawn(async move {
            let t0 = Instant::now();
            let res = tokio::task::spawn_blocking(move || st_h.all_work_queues_stats()).await;
            let lat = t0.elapsed().as_millis() as i64;
            match res {
                Ok(Ok(stats)) => {
                    let rows: Vec<Value> = stats
                        .into_iter()
                        .map(|s| {
                            let mut v = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
                            if let Some(o) = v.as_object_mut() {
                                o.insert("machine_id".into(), json!(lmid));
                                o.insert("machine_name".into(), json!(lmid));
                            }
                            v
                        })
                        .collect();
                    let status = json!({
                        "machine_id": lmid,
                        "machine_name": lmid,
                        "status": "ok",
                        "queue_count": rows.len(),
                        "latency_ms": lat,
                    });
                    (status, rows)
                }
                Ok(Err(e)) => (
                    json!({
                        "machine_id": lmid,
                        "machine_name": lmid,
                        "status": "error",
                        "queue_count": 0,
                        "latency_ms": lat,
                        "error": e.to_string(),
                    }),
                    Vec::new(),
                ),
                Err(e) => (
                    json!({
                        "machine_id": lmid,
                        "machine_name": lmid,
                        "status": "error",
                        "queue_count": 0,
                        "latency_ms": lat,
                        "error": e.to_string(),
                    }),
                    Vec::new(),
                ),
            }
        });
    }

    // Parallel remote peer queries
    for peer in peers {
        js.spawn(async move {
            let t0 = Instant::now();
            let rpc = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "queue.list",
                "params": {}
            });
            match http_json_request(&peer.addr, "POST", &peer.path, Some(&rpc), timeout_ms).await {
                Ok((200, val, _)) => {
                    let lat = t0.elapsed().as_millis() as i64;
                    let raw = val["result"]["stats"]
                        .as_array()
                        .or_else(|| val["result"]["queues"].as_array())
                        .cloned()
                        .unwrap_or_default();
                    let rows: Vec<Value> = raw
                        .into_iter()
                        .map(|mut q| {
                            if let Some(o) = q.as_object_mut() {
                                o.insert("machine_id".into(), json!(peer.machine_id));
                                o.insert("machine_name".into(), json!(peer.machine_name));
                            }
                            q
                        })
                        .collect();
                    (
                        json!({
                            "machine_id": peer.machine_id,
                            "machine_name": peer.machine_name,
                            "status": "ok",
                            "queue_count": rows.len(),
                            "latency_ms": lat,
                        }),
                        rows,
                    )
                }
                Ok((code, _, _)) => (
                    json!({
                        "machine_id": peer.machine_id,
                        "machine_name": peer.machine_name,
                        "status": "error",
                        "queue_count": 0,
                        "latency_ms": t0.elapsed().as_millis() as i64,
                        "error": format!("HTTP {code}"),
                    }),
                    Vec::new(),
                ),
                Err((kind, err)) => (
                    json!({
                        "machine_id": peer.machine_id,
                        "machine_name": peer.machine_name,
                        "status": kind,
                        "queue_count": 0,
                        "latency_ms": t0.elapsed().as_millis() as i64,
                        "error": err,
                    }),
                    Vec::new(),
                ),
            }
        });
    }

    let mut peer_status = Vec::new();
    let mut queues = Vec::new();
    while let Some(Ok((st, mut rows))) = js.join_next().await {
        peer_status.push(st);
        queues.append(&mut rows);
    }
    json!({
        "queues": queues,
        "total_queues": queues.len(),
        "peer_status": peer_status,
    })
}


// ── 4. Multi-Machine Queue Federation & Store-and-Forward Outbox ──

pub const FEDERATION_OUTBOX_QUEUE: &str = "_federation_outbox";
const PEER_CACHE_TTL: Duration = Duration::from_secs(10);
const FEDERATION_RPC_TIMEOUT_MS: u64 = 12_000;
const FEDERATION_OUTBOX_WORKER_ID: &str = "federation-outbox";
/// Threshold below `queue_store`'s 64 KiB metadata limit so normal inputs live in `metadata.original_input`.
const MAX_OUTBOX_META_INPUT_BYTES: usize = 48 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerOpStatus {
    pub machine_id: String,
    /// `"ok"` | `"offline"` | `"timeout"` | `"error"`
    pub status: String,
    pub latency_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederatedPushOutcome {
    pub target_machine: String,
    pub queue: String,
    pub job_id: String,
    pub spooled_offline: bool,
    pub deduplicated: bool,
}

#[derive(Clone)]
pub struct FederationClient {
    store: Arc<Mutex<Storage>>,
    peer_cache: Arc<Mutex<Option<(Instant, Vec<PeerEndpoint>)>>>,
    explicit_peers: Vec<PeerEndpoint>,
}

impl FederationClient {
    pub fn new(store: Arc<Mutex<Storage>>) -> Self {
        Self {
            store,
            peer_cache: Arc::new(Mutex::new(None)),
            explicit_peers: Vec::new(),
        }
    }

    pub fn with_explicit_peers(mut self, peers: Vec<PeerEndpoint>) -> Self {
        self.explicit_peers = peers;
        self
    }

    pub async fn list_peers(&self) -> Vec<PeerEndpoint> {
        if !self.explicit_peers.is_empty() {
            return self.explicit_peers.clone();
        }
        {
            let guard = self.peer_cache.lock().unwrap();
            if let Some((cached_at, ref peers)) = *guard
                && cached_at.elapsed() < PEER_CACHE_TTL
            {
                return peers.clone();
            }
        }
        let discovered = discover_hub_peer_machines().await;
        {
            let mut guard = self.peer_cache.lock().unwrap();
            if discovered.is_empty()
                && let Some((prev_ts, ref prev_peers)) = *guard
                && !prev_peers.is_empty()
                && prev_ts.elapsed() < Duration::from_secs(120)
            {
                return prev_peers.clone();
            }
            *guard = Some((Instant::now(), discovered.clone()));
        }
        discovered
    }

    pub async fn resolve_peer(&self, machine: &str) -> Option<PeerEndpoint> {
        let needle = machine.trim();
        if needle.is_empty() {
            return None;
        }
        self.list_peers().await.into_iter().find(|p| {
            p.machine_id.eq_ignore_ascii_case(needle) || p.machine_name.eq_ignore_ascii_case(needle)
        })
    }

    fn classify_local_target(&self, target_machine: Option<&str>) -> (bool, String) {
        let local_mid = { self.store.lock().unwrap().local_machine_id() };
        let is_local = match target_machine.map(str::trim).filter(|s| !s.is_empty()) {
            None => true,
            Some(t) => t.eq_ignore_ascii_case("local") || t.eq_ignore_ascii_case(&local_mid),
        };
        (is_local, local_mid)
    }

    fn spool_to_outbox(
        &self,
        target_machine: &str,
        mut original_input: WorkQueuePushInput,
    ) -> Result<FederatedPushOutcome, String> {
        let caller_idem = original_input
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        // Always ensure the forwarded payload carries an idempotency key so redelivery retries
        // never create duplicate jobs on the destination peer.
        if caller_idem.is_none() {
            original_input.idempotency_key = Some(format!("fed_{}", Uuid::now_v7().simple()));
        }

        let target_queue = original_input.queue.clone();
        let target_lane = original_input
            .lane
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_string();
        let original_input_val = serde_json::to_value(&original_input)
            .map_err(|e| format!("failed to serialize outbox queue input: {e}"))?;
        let serialized_len = serde_json::to_vec(&original_input_val)
            .map(|v| v.len())
            .unwrap_or(usize::MAX);

        let (payload_val, meta_val) = if serialized_len <= MAX_OUTBOX_META_INPUT_BYTES {
            (
                json!({
                    "target_machine": target_machine,
                    "target_queue": target_queue,
                    "target_lane": target_lane,
                }),
                json!({
                    "target_machine": target_machine,
                    "target_queue": target_queue,
                    "target_lane": target_lane,
                    "original_input": original_input_val,
                }),
            )
        } else {
            (
                json!({
                    "target_machine": target_machine,
                    "target_queue": target_queue,
                    "target_lane": target_lane,
                    "original_input": original_input_val,
                }),
                json!({
                    "target_machine": target_machine,
                    "target_queue": target_queue,
                    "target_lane": target_lane,
                    "original_input_in_payload": true,
                }),
            )
        };

        let outbox_input = WorkQueuePushInput {
            queue: FEDERATION_OUTBOX_QUEUE.to_string(),
            lane: None,
            job_type: Some("federation.queue.push".to_string()),
            payload: payload_val,
            priority: original_input.priority,
            delay_ms: None,
            ttl_ms: original_input.ttl_ms,
            max_attempts: Some(50),
            idempotency_key: caller_idem,
            origin_machine_id: original_input.origin_machine_id.clone(),
            metadata: meta_val,
        };

        let (job, deduplicated) = self
            .store
            .lock()
            .unwrap()
            .push_work_queue_job(&outbox_input)
            .map_err(|e| format!("failed to spool job to {FEDERATION_OUTBOX_QUEUE}: {e}"))?;

        Ok(FederatedPushOutcome {
            target_machine: target_machine.to_string(),
            queue: target_queue,
            job_id: job.job_id,
            spooled_offline: true,
            deduplicated,
        })
    }

    pub async fn push_queue_job(
        &self,
        target_machine: Option<&str>,
        queue: &str,
        mut input: WorkQueuePushInput,
        spool_on_offline: bool,
    ) -> Result<FederatedPushOutcome, String> {
        let trimmed_queue = queue.trim();
        if !trimmed_queue.is_empty() {
            input.queue = trimmed_queue.to_string();
        }
        if input.queue.trim().is_empty() {
            return Err("queue name cannot be empty".to_string());
        }

        let (is_local, local_mid) = self.classify_local_target(target_machine);
        if input
            .origin_machine_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            input.origin_machine_id = Some(local_mid.clone());
        }

        if is_local {
            let (job, deduplicated) = self
                .store
                .lock()
                .unwrap()
                .push_work_queue_job(&input)
                .map_err(|e| e.to_string())?;
            return Ok(FederatedPushOutcome {
                target_machine: local_mid,
                queue: job.queue,
                job_id: job.job_id,
                spooled_offline: false,
                deduplicated,
            });
        }

        let target_raw = target_machine.unwrap_or("").trim();
        let peer_opt = self.resolve_peer(target_raw).await;
        let Some(peer) = peer_opt else {
            if !is_valid_machine_slug(target_raw) {
                return Err(format!("invalid target machine slug '{target_raw}'"));
            }
            if spool_on_offline {
                return self.spool_to_outbox(target_raw, input);
            }
            return Err(format!("remote peer '{target_raw}' is offline or unknown"));
        };

        let params = serde_json::to_value(&input)
            .map_err(|e| format!("failed to serialize queue.push params: {e}"))?;
        match rpc_peer_typed(&peer, "queue.push", params, FEDERATION_RPC_TIMEOUT_MS).await {
            Ok((res, _)) => {
                let job_id = res
                    .get("job")
                    .and_then(|j| j.get("job_id"))
                    .or_else(|| res.get("job_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let res_queue = res
                    .get("job")
                    .and_then(|j| j.get("queue"))
                    .or_else(|| res.get("queue"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&input.queue)
                    .to_string();
                let deduplicated = res
                    .get("deduplicated")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                Ok(FederatedPushOutcome {
                    target_machine: peer.machine_id,
                    queue: res_queue,
                    job_id,
                    spooled_offline: false,
                    deduplicated,
                })
            }
            Err((kind, err_msg)) => {
                if (kind == "offline" || kind == "timeout") && spool_on_offline {
                    return self.spool_to_outbox(&peer.machine_id, input);
                }
                Err(format!(
                    "remote queue.push to '{}' failed ({kind}): {err_msg}",
                    peer.machine_id
                ))
            }
        }
    }

    pub async fn drain_federation_outbox(&self, max_items: usize) -> (usize, usize) {
        if max_items == 0 {
            return (0, 0);
        }
        let pulled = {
            let mut st = self.store.lock().unwrap();
            match st.pull_work_queue_jobs(
                FEDERATION_OUTBOX_QUEUE,
                max_items,
                FEDERATION_OUTBOX_WORKER_ID,
                None,
                Some(30_000),
            ) {
                Ok(jobs) => jobs,
                Err(_) => return (0, 0),
            }
        };

        let mut delivered = 0usize;
        let mut deferred = 0usize;

        for job in pulled {
            let target_machine = job
                .metadata
                .get("target_machine")
                .or_else(|| job.payload.get("target_machine"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let original_input = job
                .metadata
                .get("original_input")
                .or_else(|| job.payload.get("original_input"))
                .cloned();

            let (Some(target_machine), Some(original_input)) = (target_machine, original_input)
            else {
                let _ = self.store.lock().unwrap().nack_work_queue_job(
                    Some(FEDERATION_OUTBOX_QUEUE),
                    &job.job_id,
                    Some(FEDERATION_OUTBOX_WORKER_ID),
                    Some("malformed federation outbox entry"),
                    None,
                    true,
                );
                deferred += 1;
                continue;
            };

            let backoff_ms = 2_000u64
                .saturating_mul(1u64 << job.attempts.saturating_sub(1).min(6))
                .min(300_000);

            let Some(peer) = self.resolve_peer(&target_machine).await else {
                let _ = self.store.lock().unwrap().nack_work_queue_job(
                    Some(FEDERATION_OUTBOX_QUEUE),
                    &job.job_id,
                    Some(FEDERATION_OUTBOX_WORKER_ID),
                    Some(&format!("peer '{target_machine}' still offline")),
                    Some(backoff_ms),
                    false,
                );
                deferred += 1;
                continue;
            };

            match rpc_peer_typed(
                &peer,
                "queue.push",
                original_input,
                FEDERATION_RPC_TIMEOUT_MS,
            )
            .await
            {
                Ok((res, _)) => {
                    let _ = self.store.lock().unwrap().ack_work_queue_job(
                        Some(FEDERATION_OUTBOX_QUEUE),
                        &job.job_id,
                        Some(FEDERATION_OUTBOX_WORKER_ID),
                        Some(res),
                    );
                    delivered += 1;
                }
                Err((kind, err_msg)) => {
                    let _ = self.store.lock().unwrap().nack_work_queue_job(
                        Some(FEDERATION_OUTBOX_QUEUE),
                        &job.job_id,
                        Some(FEDERATION_OUTBOX_WORKER_ID),
                        Some(&format!("{kind}: {err_msg}")),
                        Some(backoff_ms),
                        false,
                    );
                    deferred += 1;
                }
            }
        }

        (delivered, deferred)
    }

    pub async fn pull_fan_in(
        &self,
        sources: &[(Option<String>, String)],
        limit_per_source: usize,
        worker_id: &str,
        lease_ms: u64,
        per_peer_timeout_ms: u64,
    ) -> (Vec<(Option<String>, WorkQueueJob)>, Vec<PeerOpStatus>) {
        self.pull_fan_in_with_lanes(
            sources,
            limit_per_source,
            worker_id,
            lease_ms,
            per_peer_timeout_ms,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn pull_fan_in_with_lanes(
        &self,
        sources: &[(Option<String>, String)],
        limit_per_source: usize,
        worker_id: &str,
        lease_ms: u64,
        per_peer_timeout_ms: u64,
        lanes: Option<&[String]>,
        strategy: Option<&str>,
    ) -> (Vec<(Option<String>, WorkQueueJob)>, Vec<PeerOpStatus>) {
        let limit = limit_per_source.clamp(1, 500);
        let timeout_ms = if per_peer_timeout_ms == 0 {
            3_000
        } else {
            per_peer_timeout_ms.clamp(100, 30_000)
        };
        let lanes_vec: Vec<String> = lanes
            .map(|ls| {
                ls.iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let strategy_opt: Option<String> = strategy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let local_pull_opts: Option<WorkQueuePullOptions> =
            if !lanes_vec.is_empty() || strategy_opt.is_some() {
                Some(WorkQueuePullOptions {
                    lanes: lanes_vec.clone(),
                    strategy: strategy_opt
                        .clone()
                        .unwrap_or_else(|| "priority".to_string()),
                })
            } else {
                None
            };
        let local_mid = { self.store.lock().unwrap().local_machine_id() };
        let peers = self.list_peers().await;
        let sem = Arc::new(Semaphore::new(MAX_FAN_IN_CONCURRENCY));
        let mut js: JoinSet<(Vec<(Option<String>, WorkQueueJob)>, PeerOpStatus)> = JoinSet::new();
        let mut immediate_statuses = Vec::new();

        for (machine_opt, queue_name) in sources {
            let trimmed_machine = machine_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let is_local = match trimmed_machine {
                None => true,
                Some(m) => m.eq_ignore_ascii_case("local") || m.eq_ignore_ascii_case(&local_mid),
            };

            if is_local {
                let store_arc = Arc::clone(&self.store);
                let sem_c = Arc::clone(&sem);
                let qname = queue_name.clone();
                let wid = worker_id.to_string();
                let lmid = local_mid.clone();
                let lease_opt = (lease_ms > 0).then_some(lease_ms);
                let pull_opts = local_pull_opts.clone();

                js.spawn(async move {
                    let _permit = sem_c.acquire_owned().await;
                    let t0 = Instant::now();
                    let lmid_task = lmid.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let mut st = store_arc.lock().unwrap();
                        st.pull_work_queue_jobs_with_options(
                            &qname,
                            limit,
                            &wid,
                            Some(&lmid_task),
                            lease_opt,
                            pull_opts.as_ref(),
                        )
                    })
                    .await;
                    let lat = t0.elapsed().as_millis() as i64;
                    match res {
                        Ok(Ok(jobs)) => (
                            jobs.into_iter().map(|j| (None, j)).collect(),
                            PeerOpStatus {
                                machine_id: lmid,
                                status: "ok".to_string(),
                                latency_ms: lat,
                                error: None,
                            },
                        ),
                        Ok(Err(e)) => (
                            Vec::new(),
                            PeerOpStatus {
                                machine_id: lmid,
                                status: "error".to_string(),
                                latency_ms: lat,
                                error: Some(e.to_string()),
                            },
                        ),
                        Err(e) => (
                            Vec::new(),
                            PeerOpStatus {
                                machine_id: lmid,
                                status: "error".to_string(),
                                latency_ms: lat,
                                error: Some(e.to_string()),
                            },
                        ),
                    }
                });
            } else {
                let target = trimmed_machine.unwrap();
                let Some(peer) = peers
                    .iter()
                    .find(|p| {
                        p.machine_id.eq_ignore_ascii_case(target)
                            || p.machine_name.eq_ignore_ascii_case(target)
                    })
                    .cloned()
                else {
                    immediate_statuses.push(PeerOpStatus {
                        machine_id: target.to_string(),
                        status: "offline".to_string(),
                        latency_ms: 0,
                        error: Some(format!("remote peer '{target}' not found or offline")),
                    });
                    continue;
                };

                let sem_c = Arc::clone(&sem);
                let qname = queue_name.clone();
                let wid = worker_id.to_string();
                let lmid = local_mid.clone();
                let lease_opt = (lease_ms > 0).then_some(lease_ms);
                let rpc_lanes = lanes_vec.clone();
                let rpc_strategy = strategy_opt.clone();

                js.spawn(async move {
                    let _permit = sem_c.acquire_owned().await;
                    let t0 = Instant::now();
                    let mut params = json!({
                        "queue": qname,
                        "limit": limit,
                        "worker": wid,
                        "worker_machine_id": lmid,
                    });
                    if let Some(obj) = params.as_object_mut() {
                        if let Some(l) = lease_opt {
                            obj.insert("lease_ms".into(), json!(l));
                        }
                        if !rpc_lanes.is_empty() {
                            obj.insert("lanes".into(), json!(rpc_lanes));
                        }
                        if let Some(ref strat) = rpc_strategy {
                            obj.insert("strategy".into(), json!(strat));
                        }
                    }
                    match rpc_peer_typed(&peer, "queue.pull", params, timeout_ms).await {
                        Ok((res, _)) => {
                            let lat = t0.elapsed().as_millis() as i64;
                            let jobs_val = res.get("jobs").cloned().unwrap_or_else(|| json!([]));
                            match serde_json::from_value::<Vec<WorkQueueJob>>(jobs_val) {
                                Ok(jobs) => {
                                    let pid = peer.machine_id.clone();
                                    let mapped = jobs
                                        .into_iter()
                                        .map(|j| (Some(pid.clone()), j))
                                        .collect();
                                    (
                                        mapped,
                                        PeerOpStatus {
                                            machine_id: peer.machine_id,
                                            status: "ok".to_string(),
                                            latency_ms: lat,
                                            error: None,
                                        },
                                    )
                                }
                                Err(e) => (
                                    Vec::new(),
                                    PeerOpStatus {
                                        machine_id: peer.machine_id,
                                        status: "error".to_string(),
                                        latency_ms: lat,
                                        error: Some(format!("failed to decode peer jobs: {e}")),
                                    },
                                ),
                            }
                        }
                        Err((kind, err_msg)) => (
                            Vec::new(),
                            PeerOpStatus {
                                machine_id: peer.machine_id,
                                status: kind,
                                latency_ms: t0.elapsed().as_millis() as i64,
                                error: Some(err_msg),
                            },
                        ),
                    }
                });
            }
        }

        let mut all_jobs = Vec::new();
        let mut statuses = immediate_statuses;
        while let Some(joined) = js.join_next().await {
            if let Ok((mut jobs, st)) = joined {
                all_jobs.append(&mut jobs);
                statuses.push(st);
            }
        }
        (all_jobs, statuses)
    }

    pub async fn heartbeat_job(
        &self,
        machine: Option<&str>,
        queue: &str,
        job_id: &str,
        worker_id: &str,
        extend_ms: u64,
    ) -> Result<(), String> {
        let (is_local, _) = self.classify_local_target(machine);
        let q_opt = (!queue.trim().is_empty()).then_some(queue.trim());
        let w_opt = (!worker_id.trim().is_empty()).then_some(worker_id.trim());
        let ext_opt = (extend_ms > 0).then_some(extend_ms);

        if is_local {
            self.store
                .lock()
                .unwrap()
                .heartbeat_work_queue_job(q_opt, job_id, w_opt, ext_opt)
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            let target = machine.unwrap_or("").trim();
            let peer = self
                .resolve_peer(target)
                .await
                .ok_or_else(|| format!("remote peer '{target}' is offline or unknown"))?;
            let params = json!({
                "queue": q_opt,
                "job_id": job_id,
                "worker": w_opt,
                "extend_ms": ext_opt,
            });
            rpc_peer(&peer, "queue.heartbeat", params, FEDERATION_RPC_TIMEOUT_MS)
                .await
                .map(|_| ())
        }
    }

    pub async fn ack_job(
        &self,
        machine: Option<&str>,
        queue: &str,
        job_id: &str,
        worker_id: &str,
        result: Option<Value>,
    ) -> Result<(), String> {
        let (is_local, _) = self.classify_local_target(machine);
        let q_opt = (!queue.trim().is_empty()).then_some(queue.trim());
        let w_opt = (!worker_id.trim().is_empty()).then_some(worker_id.trim());

        if is_local {
            self.store
                .lock()
                .unwrap()
                .ack_work_queue_job(q_opt, job_id, w_opt, result)
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            let target = machine.unwrap_or("").trim();
            let peer = self
                .resolve_peer(target)
                .await
                .ok_or_else(|| format!("remote peer '{target}' is offline or unknown"))?;
            let params = json!({
                "queue": q_opt,
                "job_id": job_id,
                "worker": w_opt,
                "result": result,
            });
            rpc_peer(&peer, "queue.ack", params, FEDERATION_RPC_TIMEOUT_MS)
                .await
                .map(|_| ())
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn nack_job(
        &self,
        machine: Option<&str>,
        queue: &str,
        job_id: &str,
        worker_id: &str,
        error: Option<&str>,
        retry_delay_ms: Option<u64>,
        force_dead: bool,
    ) -> Result<(), String> {
        let (is_local, _) = self.classify_local_target(machine);
        let q_opt = (!queue.trim().is_empty()).then_some(queue.trim());
        let w_opt = (!worker_id.trim().is_empty()).then_some(worker_id.trim());

        if is_local {
            self.store
                .lock()
                .unwrap()
                .nack_work_queue_job(q_opt, job_id, w_opt, error, retry_delay_ms, force_dead)
                .map(|_| ())
                .map_err(|e| e.to_string())
        } else {
            let target = machine.unwrap_or("").trim();
            let peer = self
                .resolve_peer(target)
                .await
                .ok_or_else(|| format!("remote peer '{target}' is offline or unknown"))?;
            let params = json!({
                "queue": q_opt,
                "job_id": job_id,
                "worker": w_opt,
                "error": error,
                "retry_delay_ms": retry_delay_ms,
                "dead": force_dead,
                "force_dead": force_dead,
            });
            rpc_peer(&peer, "queue.nack", params, FEDERATION_RPC_TIMEOUT_MS)
                .await
                .map(|_| ())
        }
    }

    pub async fn send_remote_agent_message(
        &self,
        target_machine: &str,
        mut payload: Value,
    ) -> Result<Value, String> {
        let target = target_machine.trim();
        // Ensure every forwarded remote message carries an idempotency_key so automatic
        // transport retries guarantee exactly-once delivery with zero duplicates and zero drops.
        if let Some(obj) = payload.as_object_mut() {
            let has_idem = obj
                .get("idempotency_key")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !has_idem {
                obj.insert(
                    "idempotency_key".to_string(),
                    json!(format!("mesh_{}", uuid::Uuid::now_v7().simple())),
                );
            }
        }
        let backoffs_ms = [120u64, 300u64];
        let mut last_err = String::new();
        for attempt in 0..=backoffs_ms.len() {
            let Some(peer) = self.resolve_peer(target).await else {
                last_err = format!("remote peer '{target}' is offline or unknown");
                if attempt < backoffs_ms.len() {
                    tokio::time::sleep(std::time::Duration::from_millis(backoffs_ms[attempt])).await;
                    continue;
                }
                return Err(last_err);
            };
            match rpc_peer(&peer, "msg.send", payload.clone(), FEDERATION_RPC_TIMEOUT_MS).await {
                Ok((res, _)) => return Ok(res),
                Err(e) => {
                    let low = e.to_ascii_lowercase();
                    let transient = low.contains("timeout")
                        || low.contains("reset")
                        || low.contains("eof")
                        || low.contains("broken pipe")
                        || low.contains("closed")
                        || low.contains("connection refused")
                        || low.contains("http 502")
                        || low.contains("http 503")
                        || low.contains("http 504");
                    last_err = e;
                    if transient && attempt < backoffs_ms.len() {
                        tokio::time::sleep(std::time::Duration::from_millis(backoffs_ms[attempt]))
                            .await;
                        continue;
                    }
                    return Err(last_err);
                }
            }
        }
        Err(last_err)
    }

    /// Forwards an arbitrary JSON-RPC method to a connected remote peer machine, preserving the
    /// remote daemon's exact JSON-RPC error code, message, and structured `data` (e.g. `policy_key`).
    pub async fn rpc_remote(
        &self,
        target_machine: &str,
        method: &str,
        params: Value,
    ) -> Result<Value, RemoteRpcError> {
        let target = target_machine.trim();
        let peer = match self.resolve_peer(target).await {
            Some(p) => p,
            None => {
                // Brief retry in case peer discovery was mid-refresh
                tokio::time::sleep(Duration::from_millis(150)).await;
                self.resolve_peer(target).await.ok_or_else(|| RemoteRpcError {
                    code: -32004,
                    message: format!("remote peer '{target}' is offline or unknown"),
                    data: Some(json!({ "machine": target })),
                })?
            }
        };
        let (res, _) = rpc_peer_passthrough(&peer, method, params, FEDERATION_RPC_TIMEOUT_MS).await?;
        Ok(res)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceOverviewKind {
    Vault,
    Adapter,
    Loop,
    Webhook,
    Flow,
    Msg,
}

impl ResourceOverviewKind {
    fn parse(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "vault" | "secret" | "secrets" => Some(Self::Vault),
            "adapter" | "adapters" => Some(Self::Adapter),
            "loop" | "loops" => Some(Self::Loop),
            "webhook" | "webhooks" => Some(Self::Webhook),
            "flow" | "flows" => Some(Self::Flow),
            "msg" | "msgs" | "message" | "messages" => Some(Self::Msg),
            _ => None,
        }
    }

    fn rpc_method(self) -> &'static str {
        match self {
            Self::Vault => "vault.list",
            Self::Adapter => "adapter.list",
            Self::Loop => "loop.list",
            Self::Webhook => "webhook.list",
            Self::Flow => "flow.list",
            Self::Msg => "msg.list",
        }
    }

    fn list_key(self) -> &'static str {
        match self {
            Self::Vault => "secrets",
            Self::Adapter => "adapters",
            Self::Loop => "loops",
            Self::Webhook => "webhooks",
            Self::Flow => "flows",
            Self::Msg => "messages",
        }
    }
}

/// Parallel multi-machine scatter-gather overview for `"vault"` (write-only metadata ONLY!),
/// `"adapter"`, `"loop"`, `"webhook"`, `"flow"`, and `"msg"` resources across `local` and every
/// connected Tailcat/SSH peer.
pub async fn collect_multimachine_resource_overview(
    store: Arc<Mutex<Storage>>,
    kind: &str,
    target_machines: Option<Vec<String>>,
    explicit_peers: Vec<PeerEndpoint>,
    per_peer_timeout_ms: u64,
) -> Value {
    let Some(res_kind) = ResourceOverviewKind::parse(kind) else {
        return json!({
            "error": format!("unsupported resource overview kind '{kind}'"),
            "total": 0,
            "peer_status": [],
        });
    };

    let timeout_ms = if per_peer_timeout_ms == 0 {
        3000
    } else {
        per_peer_timeout_ms.clamp(200, 30_000)
    };
    let rpc_method = res_kind.rpc_method();
    let list_key = res_kind.list_key();
    let local_mid = { store.lock().unwrap().local_machine_id() };

    let wants = |id: &str, name: &str| -> bool {
        let Some(ref filter) = target_machines else {
            return true;
        };
        if filter.is_empty()
            || filter
                .iter()
                .any(|f| f.eq_ignore_ascii_case("all") || f == "*")
        {
            return true;
        }
        filter.iter().any(|f| {
            f.eq_ignore_ascii_case(id)
                || f.eq_ignore_ascii_case(name)
                || (f.eq_ignore_ascii_case("local") && id == local_mid)
        })
    };

    let mut peers = explicit_peers;
    if peers.is_empty() && target_machines.as_deref() != Some(&["local".to_string()]) {
        peers = discover_hub_peer_machines().await;
    }
    peers.retain(|p| wants(&p.machine_id, &p.machine_name));

    let sem = Arc::new(Semaphore::new(MAX_FAN_IN_CONCURRENCY));
    let mut js: JoinSet<(Value, Vec<Value>)> = JoinSet::new();

    if wants("local", &local_mid) {
        let st_h = { store.lock().unwrap().concurrent_handle() };
        let lmid = local_mid.clone();
        let sem_c = Arc::clone(&sem);
        js.spawn(async move {
            let _permit = sem_c.acquire_owned().await;
            let t0 = Instant::now();
            let res = tokio::task::spawn_blocking(move || match res_kind {
                ResourceOverviewKind::Vault => st_h
                    .vault_list_secrets()
                    .map(|rows| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
                ResourceOverviewKind::Adapter => st_h
                    .list_api_adapters()
                    .map(|rows| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
                ResourceOverviewKind::Loop => st_h
                    .list_native_loops()
                    .map(|rows| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
                ResourceOverviewKind::Webhook => st_h
                    .list_webhooks()
                    .map(|rows| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
                ResourceOverviewKind::Flow => st_h
                    .list_flow_specs()
                    .map(|rows| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
                ResourceOverviewKind::Msg => st_h
                    .list_agent_messages(None, None, None, None, 0, 500)
                    .map(|(rows, _)| rows.into_iter().map(|r| json!(r)).collect::<Vec<_>>()),
            })
            .await;
            let lat = t0.elapsed().as_millis() as i64;
            match res {
                Ok(Ok(mut rows)) => {
                    for r in &mut rows {
                        if let Some(o) = r.as_object_mut() {
                            o.insert("machine_id".into(), json!(lmid));
                        }
                    }
                    (
                        json!({
                            "machine_id": lmid,
                            "machine_name": lmid,
                            "status": "ok",
                            "count": rows.len(),
                            "latency_ms": lat,
                        }),
                        rows,
                    )
                }
                Ok(Err(e)) => (
                    json!({
                        "machine_id": lmid,
                        "machine_name": lmid,
                        "status": "error",
                        "count": 0,
                        "latency_ms": lat,
                        "error": e.to_string(),
                    }),
                    Vec::new(),
                ),
                Err(e) => (
                    json!({
                        "machine_id": lmid,
                        "machine_name": lmid,
                        "status": "error",
                        "count": 0,
                        "latency_ms": lat,
                        "error": e.to_string(),
                    }),
                    Vec::new(),
                ),
            }
        });
    }

    for peer in peers {
        let sem_c = Arc::clone(&sem);
        js.spawn(async move {
            let _permit = sem_c.acquire_owned().await;
            let t0 = Instant::now();
            match rpc_peer_typed(&peer, rpc_method, json!({}), timeout_ms).await {
                Ok((val, _)) => {
                    let lat = t0.elapsed().as_millis() as i64;
                    let mut rows = val
                        .get(list_key)
                        .and_then(|v| v.as_array())
                        .or_else(|| val.as_array())
                        .cloned()
                        .unwrap_or_default();
                    for r in &mut rows {
                        if let Some(o) = r.as_object_mut() {
                            o.insert("machine_id".into(), json!(peer.machine_id));
                        }
                    }
                    (
                        json!({
                            "machine_id": peer.machine_id,
                            "machine_name": peer.machine_name,
                            "status": "ok",
                            "count": rows.len(),
                            "latency_ms": lat,
                        }),
                        rows,
                    )
                }
                Err((k, err)) => (
                    json!({
                        "machine_id": peer.machine_id,
                        "machine_name": peer.machine_name,
                        "status": k,
                        "count": 0,
                        "latency_ms": t0.elapsed().as_millis() as i64,
                        "error": err,
                    }),
                    Vec::new(),
                ),
            }
        });
    }

    let mut peer_status = Vec::new();
    let mut items = Vec::new();
    while let Some(Ok((st, mut rows))) = js.join_next().await {
        peer_status.push(st);
        items.append(&mut rows);
    }
    json!({
        list_key: items,
        "total": items.len(),
        "peer_status": peer_status,
    })
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mesh_http_rejects_crlf_and_invalid_machine_slugs() {
        assert!(is_valid_machine_slug("laptop-01.prod_a"));
        assert!(!is_valid_machine_slug(""));
        assert!(!is_valid_machine_slug("laptop HTTP/1.1\r\nHost: evil"));
        assert!(!is_valid_machine_slug("../etc"));

        let err = http_json_request(
            "127.0.0.1:3478",
            "GET",
            "/api/rpc?machine=a\r\nX-Injected: 1",
            None,
            500,
        )
        .await
        .unwrap_err();
        assert!(err.1.contains("CRLF"));

        let bad_peer = PeerEndpoint {
            machine_id: "../bad".into(),
            machine_name: "bad".into(),
            addr: "127.0.0.1:3478".into(),
            path: "/api/rpc".into(),
        };
        let rpc_err = rpc_peer(&bad_peer, "queue.list", json!({}), 500)
            .await
            .unwrap_err();
        assert!(rpc_err.contains("invalid peer machine_id"));
    }

    #[tokio::test]
    async fn chunked_http_response_decoding_and_rpc_peer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{"hello":"chunked-mesh","items":[1,2,3]}}"#;
            let mid = body.len() / 2;
            let p1 = &body[..mid];
            let p2 = &body[mid..];
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x};ext=demo\r\n{}\r\n{:x}\r\n{}\r\n0\r\nX-Trailer: done\r\n\r\n",
                p1.len(),
                p1,
                p2.len(),
                p2,
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });

        let peer = PeerEndpoint {
            machine_id: "chunked-peer".into(),
            machine_name: "chunked".into(),
            addr,
            path: "/api/rpc?machine=chunked-peer".into(),
        };
        let (res, _offset) = rpc_peer(&peer, "ping.test", json!({"x": 1}), 2_000)
            .await
            .expect("chunked RPC should decode cleanly");
        assert_eq!(res["hello"], "chunked-mesh");
        assert_eq!(res["items"], json!([1, 2, 3]));
        srv.await.unwrap();

        // Direct unit check on decode_chunked_body cap enforcement & malformed inputs.
        assert!(decode_chunked_body(b"5\r\nhello\r\n0\r\n\r\n", 4).is_err());
        assert!(decode_chunked_body(b"5\r\nhel", 64).is_err());
        assert_eq!(
            decode_chunked_body(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n", 64).unwrap(),
            b"hello world"
        );
    }

    #[tokio::test]
    async fn mtls_required_fails_closed_and_tls13_mtls_roundtrip_succeeds() {
        let tmp = tempfile::tempdir().unwrap();
        let rt_dir = tmp.path().join("run");
        let tls_dir = tmp.path().join("tls");
        std::fs::create_dir_all(&rt_dir).unwrap();

        // 1. Fail-closed: env_required=true with no mtls.json must refuse plaintext HTTP!
        let fail_res = http_json_request_with_context(
            "127.0.0.1:3478",
            "GET",
            "/api/machines",
            None,
            500,
            &rt_dir,
            3478,
            false,
            true,
            Some(&tls_dir),
            false,
        )
        .await;
        let err = fail_res.unwrap_err();
        assert!(
            err.1.contains("mTLS is required"),
            "expected fail-closed mTLS error, got: {err:?}"
        );

        // 2. Real TLS 1.3 mTLS chunked HTTP/1.1 RPC round-trip!
        lattice_ipc::x509::init_pki_dir(
            &tls_dir,
            "test-host",
            30,
            30,
            lattice_ipc::x509::KeyAlg::Ed25519,
            false,
        )
        .unwrap();

        let (ca_pem, srv_cert, srv_key) =
            lattice_ipc::tls::load_server_pem_triplet(Some(&tls_dir), "daemon").unwrap();
        let srv_cfg =
            lattice_ipc::tls::build_mtls_server_config(&ca_pem, &srv_cert, &srv_key).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(srv_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_port = listener.local_addr().unwrap().port();

        let disc = lattice_ipc::tls::MtlsDiscovery {
            version: 1,
            enabled: true,
            required: true,
            pqc_required: false,
            min_tls_version: "1.3".into(),
            bind: "127.0.0.1".into(),
            control_tls_port: 0,
            pty_tls_port: 0,
            web_mtls_port: Some(tls_port),
            unix_sockets_enabled: false,
            ca_fingerprint_sha256: "test".into(),
            daemon_cert_fingerprint_sha256: "test".into(),
            daemon_cert_not_after: "2099-01-01T00:00:00Z".into(),
            pid: std::process::id(),
            updated_at: "2026-01-01T00:00:00Z".into(),
        };
        lattice_ipc::tls::write_mtls_discovery(&rt_dir, &disc).unwrap();

        let srv = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls_sock = acceptor.accept(tcp).await.unwrap();
            let mut req_buf = vec![0u8; 4096];
            let _ = tls_sock.read(&mut req_buf).await;
            let body = r#"{"jsonrpc":"2.0","id":1,"result":{"mtls":true}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                body.len(),
                body
            );
            tls_sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = tls_sock.shutdown().await;
        });

        let resolved =
            resolve_local_hub_addr_with(&rt_dir, 3478, false, true, Some(&tls_dir)).unwrap();
        assert_eq!(resolved, format!("https://127.0.0.1:{tls_port}"));

        let (code, val, _) = http_json_request_with_context(
            &resolved,
            "POST",
            "/api/rpc?machine=peer-a",
            Some(&json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{}})),
            3_000,
            &rt_dir,
            3478,
            false,
            true,
            Some(&tls_dir),
            false,
        )
        .await
        .expect("TLS 1.3 mTLS chunked request should succeed");
        assert_eq!(code, 200);
        assert_eq!(val["result"]["mtls"], true);
        srv.await.unwrap();

        // 3. Fail-closed when required=true and client PEMs are missing!
        let missing_tls = tmp.path().join("missing-tls");
        let missing_res =
            resolve_local_hub_addr_with(&rt_dir, 3478, false, true, Some(&missing_tls));
        assert!(missing_res.is_err());
    }

    async fn read_http_json_request(sock: &mut TcpStream) -> Value {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let hdr = String::from_utf8_lossy(&buf[..pos]);
                let cl = hdr
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + cl {
                    return serde_json::from_slice(&buf[pos + 4..pos + 4 + cl])
                        .unwrap_or_else(|_| json!({}));
                }
            }
        }
        json!({})
    }

    async fn write_http_json_response(sock: &mut TcpStream, body: &Value) {
        let bytes = serde_json::to_vec(body).unwrap();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        let _ = sock.write_all(hdr.as_bytes()).await;
        let _ = sock.write_all(&bytes).await;
        let _ = sock.shutdown().await;
    }

    #[tokio::test]
    async fn federation_push_spool_and_drain_outbox_with_dedup() {
        let tmp = tempfile::tempdir().unwrap();
        let local_store = Arc::new(Mutex::new(Storage::open(&tmp.path().join("local")).unwrap()));
        let remote_store = Arc::new(Mutex::new(Storage::open(&tmp.path().join("remote")).unwrap()));

        // Start a mock remote peer server backed by a real Storage instance.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let online_addr = listener.local_addr().unwrap().to_string();
        let remote_store_srv = Arc::clone(&remote_store);
        let push_hits = Arc::new(AtomicUsize::new(0));
        let push_hits_srv = Arc::clone(&push_hits);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop_flag);

        let srv = tokio::spawn(async move {
            while !stop_srv.load(AtomicOrdering::Relaxed) {
                let Ok(Ok((mut sock, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    continue;
                };
                let req = read_http_json_request(&mut sock).await;
                let method = req["method"].as_str().unwrap_or("");
                let params = req["params"].clone();
                if method == "queue.push" {
                    push_hits_srv.fetch_add(1, AtomicOrdering::SeqCst);
                    let input: WorkQueuePushInput = serde_json::from_value(params).unwrap();
                    let (job, dedup) = remote_store_srv
                        .lock()
                        .unwrap()
                        .push_work_queue_job(&input)
                        .unwrap();
                    write_http_json_response(
                        &mut sock,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": { "job": job, "deduplicated": dedup }
                        }),
                    )
                    .await;
                }
            }
        });

        // 1. Direct push to online peer succeeds immediately.
        let online_client = FederationClient::new(Arc::clone(&local_store)).with_explicit_peers(
            vec![PeerEndpoint {
                machine_id: "gpu-box".into(),
                machine_name: "gpu".into(),
                addr: online_addr.clone(),
                path: "/api/rpc?machine=gpu-box".into(),
            }],
        );
        let direct = online_client
            .push_queue_job(
                Some("gpu-box"),
                "builds",
                WorkQueuePushInput {
                    queue: "builds".into(),
                    payload: json!({"step": "direct"}),
                    idempotency_key: Some("direct-1".into()),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        assert!(!direct.spooled_offline);
        assert!(!direct.deduplicated);
        assert_eq!(direct.target_machine, "gpu-box");

        // 2. Push while peer is offline spools into `_federation_outbox` and preserves idempotency key!
        let offline_client = FederationClient::new(Arc::clone(&local_store)).with_explicit_peers(
            vec![PeerEndpoint {
                machine_id: "gpu-box".into(),
                machine_name: "gpu".into(),
                addr: "127.0.0.1:1".into(), // Guaranteed refused/offline
                path: "/api/rpc?machine=gpu-box".into(),
            }],
        );
        let spooled_1 = offline_client
            .push_queue_job(
                Some("gpu-box"),
                "builds",
                WorkQueuePushInput {
                    queue: "builds".into(),
                    payload: json!({"step": "offline-job"}),
                    idempotency_key: Some("offline-idem-42".into()),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        assert!(spooled_1.spooled_offline);
        assert!(!spooled_1.deduplicated);

        // Repeating the same push while offline deduplicates locally in `_federation_outbox`!
        let spooled_2 = offline_client
            .push_queue_job(
                Some("gpu-box"),
                "builds",
                WorkQueuePushInput {
                    queue: "builds".into(),
                    payload: json!({"step": "offline-job"}),
                    idempotency_key: Some("offline-idem-42".into()),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        assert!(spooled_2.spooled_offline);
        assert!(spooled_2.deduplicated);
        assert_eq!(spooled_1.job_id, spooled_2.job_id);

        // 3. Peer comes online -> drain_federation_outbox delivers once and acks!
        let (delivered, deferred) = online_client.drain_federation_outbox(10).await;
        assert_eq!(delivered, 1);
        assert_eq!(deferred, 0);

        // Second drain has nothing left to deliver.
        let (delivered_2, deferred_2) = online_client.drain_federation_outbox(10).await;
        assert_eq!(delivered_2, 0);
        assert_eq!(deferred_2, 0);

        // Remote queue has exactly 2 distinct jobs ("direct" + "offline-job"), zero duplicates!
        let (remote_jobs, total) = remote_store
            .lock()
            .unwrap()
            .list_work_queue_jobs("builds", None, 0, 50)
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(remote_jobs.len(), 2);
        assert!(remote_jobs
            .iter()
            .any(|j| j.idempotency_key.as_deref() == Some("offline-idem-42")));

        // Re-pushing the same idempotency key directly to remote also deduplicates!
        let dup_push = online_client
            .push_queue_job(
                Some("gpu-box"),
                "builds",
                WorkQueuePushInput {
                    queue: "builds".into(),
                    payload: json!({"step": "offline-job"}),
                    idempotency_key: Some("offline-idem-42".into()),
                    ..Default::default()
                },
                true,
            )
            .await
            .unwrap();
        assert!(dup_push.deduplicated);
        assert_eq!(
            remote_store
                .lock()
                .unwrap()
                .list_work_queue_jobs("builds", None, 0, 50)
                .unwrap()
                .1,
            2
        );

        stop_flag.store(true, AtomicOrdering::Relaxed);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn pull_fan_in_partial_failure_resilience_and_remote_lifecycle_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let local_store = Arc::new(Mutex::new(Storage::open(&tmp.path().join("local")).unwrap()));
        let remote_store = Arc::new(Mutex::new(Storage::open(&tmp.path().join("remote")).unwrap()));

        // Seed 1 job locally and 1 job on healthy remote peer.
        local_store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tasks".into(),
                payload: json!({"from": "local"}),
                ..Default::default()
            })
            .unwrap();
        remote_store
            .lock()
            .unwrap()
            .push_work_queue_job(&WorkQueuePushInput {
                queue: "tasks".into(),
                payload: json!({"from": "healthy-peer"}),
                ..Default::default()
            })
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap().to_string();
        let remote_store_srv = Arc::clone(&remote_store);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop_flag);

        let srv = tokio::spawn(async move {
            while !stop_srv.load(AtomicOrdering::Relaxed) {
                let Ok(Ok((mut sock, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    continue;
                };
                let req = read_http_json_request(&mut sock).await;
                let method = req["method"].as_str().unwrap_or("");
                let params = req["params"].clone();
                let result = match method {
                    "queue.pull" => {
                        let q = params["queue"].as_str().unwrap();
                        let limit = params["limit"].as_u64().unwrap_or(1) as usize;
                        let worker = params["worker"].as_str().unwrap_or("w");
                        let lease = params["lease_ms"].as_u64();
                        let jobs = remote_store_srv
                            .lock()
                            .unwrap()
                            .pull_work_queue_jobs(q, limit, worker, None, lease)
                            .unwrap();
                        json!({ "queue": q, "jobs": jobs, "count": jobs.len() })
                    }
                    "queue.heartbeat" => {
                        let job = remote_store_srv
                            .lock()
                            .unwrap()
                            .heartbeat_work_queue_job(
                                params["queue"].as_str(),
                                params["job_id"].as_str().unwrap(),
                                params["worker"].as_str(),
                                params["extend_ms"].as_u64(),
                            )
                            .unwrap();
                        json!({ "job": job })
                    }
                    "queue.ack" => {
                        let job = remote_store_srv
                            .lock()
                            .unwrap()
                            .ack_work_queue_job(
                                params["queue"].as_str(),
                                params["job_id"].as_str().unwrap(),
                                params["worker"].as_str(),
                                params.get("result").cloned(),
                            )
                            .unwrap();
                        json!({ "job": job })
                    }
                    "msg.send" => json!({ "ok": true, "forwarded": params }),
                    _ => json!({}),
                };
                write_http_json_response(
                    &mut sock,
                    &json!({ "jsonrpc": "2.0", "id": 1, "result": result }),
                )
                .await;
            }
        });

        let client = FederationClient::new(Arc::clone(&local_store)).with_explicit_peers(vec![
            PeerEndpoint {
                machine_id: "healthy-peer".into(),
                machine_name: "healthy".into(),
                addr: peer_addr,
                path: "/api/rpc?machine=healthy-peer".into(),
            },
            PeerEndpoint {
                machine_id: "dead-peer".into(),
                machine_name: "dead".into(),
                addr: "127.0.0.1:1".into(),
                path: "/api/rpc?machine=dead-peer".into(),
            },
        ]);

        let sources = vec![
            (None, "tasks".to_string()),
            (Some("healthy-peer".to_string()), "tasks".to_string()),
            (Some("dead-peer".to_string()), "tasks".to_string()),
        ];
        let (jobs, statuses) = client
            .pull_fan_in(&sources, 5, "worker-1", 15_000, 1_500)
            .await;

        assert_eq!(jobs.len(), 2, "expected local + healthy remote jobs");
        assert!(jobs.iter().any(|(m, j)| m.is_none() && j.payload["from"] == "local"));
        let remote_job = jobs
            .iter()
            .find(|(m, _)| m.as_deref() == Some("healthy-peer"))
            .map(|(_, j)| j.clone())
            .expect("expected job from healthy-peer");
        assert_eq!(remote_job.payload["from"], "healthy-peer");

        assert_eq!(statuses.len(), 3);
        assert!(statuses
            .iter()
            .any(|s| s.machine_id == "healthy-peer" && s.status == "ok"));
        assert!(statuses
            .iter()
            .any(|s| s.machine_id == "dead-peer" && s.status == "offline"));

        // Verify remote heartbeat + ack + msg.send forwarding.
        client
            .heartbeat_job(
                Some("healthy-peer"),
                "tasks",
                &remote_job.job_id,
                "worker-1",
                20_000,
            )
            .await
            .unwrap();
        client
            .ack_job(
                Some("healthy-peer"),
                "tasks",
                &remote_job.job_id,
                "worker-1",
                Some(json!({"done": true})),
            )
            .await
            .unwrap();
        let acked = remote_store
            .lock()
            .unwrap()
            .get_work_queue_job(Some("tasks"), &remote_job.job_id)
            .unwrap();
        assert_eq!(acked.status, "completed");

        let msg_res = client
            .send_remote_agent_message("healthy-peer", json!({"to_target": "coder", "text": "hi"}))
            .await
            .unwrap();
        assert_eq!(msg_res["ok"], true);
        assert_eq!(msg_res["forwarded"]["text"], "hi");

        stop_flag.store(true, AtomicOrdering::Relaxed);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn multimachine_resource_overview_supports_loop_webhook_flow_and_msg() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(Storage::open(tmp.path()).unwrap()));

        // Seed 1 local loop, 1 webhook, 1 flow, and 1 agent message.
        {
            let mut st = store.lock().unwrap();
            let loop_in: lattice_storage::NativeLoopUpsertInput = serde_json::from_value(json!({
                "name": "local-poller",
                "kind": "queue_consumer",
                "interval_ms": 5000,
                "source": { "queue": "events" },
                "action": {}
            }))
            .unwrap();
            st.upsert_native_loop(&loop_in).unwrap();

            let wh_in: lattice_storage::WebhookUpsertInput = serde_json::from_value(json!({
                "slug": "github-events",
                "auth_mode": "none",
                "target_queue": "events"
            }))
            .unwrap();
            st.upsert_webhook(&wh_in).unwrap();

            let flow_in: lattice_storage::FlowUpsertInput = serde_json::from_value(json!({
                "name": "triage-flow",
                "manifest": { "version": 1 }
            }))
            .unwrap();
            st.upsert_flow_spec(&flow_in).unwrap();

            let msg_in: lattice_storage::AgentMessageEnqueueInput = serde_json::from_value(json!({
                "from_seat": "planner",
                "to_target": "coder",
                "text": "hello from local"
            }))
            .unwrap();
            st.enqueue_agent_message(&msg_in, false).unwrap();
        }

        // Mock remote peer responding to loop.list, webhook.list, flow.list, msg.list!
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap().to_string();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop_flag);

        let srv = tokio::spawn(async move {
            while !stop_srv.load(AtomicOrdering::Relaxed) {
                let Ok(Ok((mut sock, _))) =
                    tokio::time::timeout(Duration::from_millis(200), listener.accept()).await
                else {
                    continue;
                };
                let req = read_http_json_request(&mut sock).await;
                let method = req["method"].as_str().unwrap_or("");
                let result = match method {
                    "loop.list" => json!({ "loops": [{ "name": "remote-loop" }] }),
                    "webhook.list" => json!({ "webhooks": [{ "slug": "remote-hook" }] }),
                    "flow.list" => json!({ "flows": [{ "name": "remote-flow" }] }),
                    "msg.list" => json!({ "messages": [{ "msg_id": "m_remote_1", "text": "hi" }] }),
                    _ => json!({}),
                };
                write_http_json_response(
                    &mut sock,
                    &json!({ "jsonrpc": "2.0", "id": 1, "result": result }),
                )
                .await;
            }
        });

        let peers = vec![
            PeerEndpoint {
                machine_id: "remote-a".into(),
                machine_name: "remote-a".into(),
                addr: peer_addr,
                path: "/api/rpc?machine=remote-a".into(),
            },
            PeerEndpoint {
                machine_id: "offline-b".into(),
                machine_name: "offline-b".into(),
                addr: "127.0.0.1:1".into(),
                path: "/api/rpc?machine=offline-b".into(),
            },
        ];

        for (kind, list_key) in [
            ("loop", "loops"),
            ("webhook", "webhooks"),
            ("flow", "flows"),
            ("msg", "messages"),
        ] {
            let overview = collect_multimachine_resource_overview(
                Arc::clone(&store),
                kind,
                None,
                peers.clone(),
                1_500,
            )
            .await;
            assert_eq!(
                overview["total"].as_u64(),
                Some(2),
                "expected 1 local + 1 remote for kind={kind}, got: {overview}"
            );
            assert_eq!(overview[list_key].as_array().unwrap().len(), 2);
            let statuses = overview["peer_status"].as_array().unwrap();
            assert_eq!(statuses.len(), 3);
            assert!(statuses
                .iter()
                .any(|s| s["machine_id"] == "remote-a" && s["status"] == "ok"));
            assert!(statuses
                .iter()
                .any(|s| s["machine_id"] == "offline-b" && s["status"] == "offline"));
        }

        stop_flag.store(true, AtomicOrdering::Relaxed);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn exchange_http_json_sends_mesh_peer_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_addr = listener.local_addr().unwrap();
        let addr = local_addr.to_string();
        let port = local_addr.port();
        let expected_peer_id = local_mesh_peer_id();

        let srv = tokio::spawn(async move {
            for _ in 0..5 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&buf[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        let hdr = String::from_utf8_lossy(&buf[..end - 4]).to_string();
                        let peer_hdr = hdr.lines().find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("x-lattice-mesh-peer")
                                .then(|| v.trim().to_string())
                        });
                        write_http_json_response(
                            &mut sock,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": { "peer_header": peer_hdr }
                            }),
                        )
                        .await;
                        let _ = sock.shutdown().await;
                        break;
                    }
                }
            }
        });

        // 1. Direct remote peer (`send_mesh_peer_header = true`) MUST send X-Lattice-Mesh-Peer
        let direct_peer = PeerEndpoint {
            machine_id: "remote-check".into(),
            machine_name: "remote-check".into(),
            addr: addr.clone(),
            path: "/api/rpc".into(),
        };
        let (res_direct, _) = rpc_peer(&direct_peer, "policy.get", json!({}), 2_000)
            .await
            .unwrap();
        assert_eq!(
            res_direct["peer_header"].as_str(),
            Some(expected_peer_id.as_str()),
            "direct remote peer call must include X-Lattice-Mesh-Peer"
        );

        // 2. Local Hub forwarding (`POST /api/rpc?machine=<peer>`) MUST omit X-Lattice-Mesh-Peer
        let hub_forwarded_peer = PeerEndpoint {
            machine_id: "remote-check".into(),
            machine_name: "remote-check".into(),
            addr: addr.clone(),
            path: "/api/rpc?machine=remote-check".into(),
        };
        let (res_hub_fwd, _) = rpc_peer(&hub_forwarded_peer, "policy.get", json!({}), 2_000)
            .await
            .unwrap();
        assert!(
            res_hub_fwd["peer_header"].is_null(),
            "local Hub /api/rpc?machine=<peer> must omit X-Lattice-Mesh-Peer, got: {res_hub_fwd}"
        );

        // 3. Local Hub discovery (`GET /api/machines`, send_mesh_peer_header = false) MUST omit X-Lattice-Mesh-Peer
        let (code_disc, res_disc, _) =
            http_json_request_local_hub(&addr, "GET", "/api/machines", None, 2_000)
                .await
                .unwrap();
        assert_eq!(code_disc, 200);
        assert!(
            res_disc["result"]["peer_header"].is_null(),
            "local Hub GET /api/machines must omit X-Lattice-Mesh-Peer, got: {res_disc}"
        );

        // 4. Direct exchange_http_json with send_mesh_peer_header = false omits header
        let mut raw_stream = TcpStream::connect(&addr).await.unwrap();
        let (_, res_false, _) = exchange_http_json(
            &mut raw_stream,
            &addr,
            "GET",
            "/api/machines",
            None,
            now_epoch_ms(),
            false,
        )
        .await
        .unwrap();
        assert!(
            res_false["result"]["peer_header"].is_null(),
            "exchange_http_json(send_mesh_peer_header=false) must omit X-Lattice-Mesh-Peer"
        );

        // 5. Targeting the local Hub port suppresses X-Lattice-Mesh-Peer even when send_mesh_peer_header=true
        let tmp = tempfile::tempdir().unwrap();
        let (_, res_local_hub_port, _) = http_json_request_with_context(
            &addr,
            "POST",
            "/api/rpc",
            Some(&json!({"jsonrpc":"2.0","id":1,"method":"policy.get","params":{}})),
            2_000,
            tmp.path(),
            port,
            false,
            false,
            None,
            true,
        )
        .await
        .unwrap();
        assert!(
            res_local_hub_port["result"]["peer_header"].is_null(),
            "requests to local Hub port must omit X-Lattice-Mesh-Peer"
        );

        srv.await.unwrap();
    }
}
