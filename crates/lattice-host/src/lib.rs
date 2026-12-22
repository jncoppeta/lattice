//! Zero-CVE Pure-Rust Headless Lattice Host Server (`crates/lattice-host`).
//!
//! Replaces the ~110 MB embedded Bun/Node `web/server.mjs` runtime for headless CLI-only hosts
//! (`lattice host start`, `lattice tailcat serve`) while adding **ZERO new third-party crates**
//! and strictly preserving Lattice's 2-component architecture.
//!
//! Security properties:
//! - TLS 1.3 PQC mTLS (`X25519MLKEM768` + `ring`) via `lattice-ipc::tls` when mTLS is enabled.
//! - Per-boot `host.token` (`0600`) Bearer enforcement when `strict_localhost_auth` is enabled.
//! - Single Active Controller Lock (`409 CONTROLLER_OCCUPIED` for any second remote controller).
//! - Full 17-toggle `MeshRbacPolicy` enforcement (authenticating to the daemon as role `"web"`
//!   so `is_local_cli_control == false` and local CLI-only mutations stay protected).
//! - DNS rebinding `Host` validation + remote `?machine=` pivot rejection.
//! - Anti-dump (`PR_SET_DUMPABLE=0`/`PT_DENY_ATTACH`) + Linux `seccomp-bpf` no-execve isolation.

pub mod controller;
pub mod fs_api;
pub mod http_ws;
pub mod ws;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

#[cfg(target_os = "linux")]
fn read_linux_cpu_percent() -> Option<u32> {
    static PREV_CPU: OnceLock<Mutex<Option<(u64, u64)>>> = OnceLock::new();
    let parse_cpu = || -> Option<(u64, u64)> {
        let raw = std::fs::read_to_string("/proc/stat").ok()?;
        let line = raw.lines().find(|l| l.starts_with("cpu "))?;
        let vals: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|s| s.parse::<u64>().ok())
            .collect();
        if vals.len() < 4 {
            return None;
        }
        let idle = vals[3].saturating_add(*vals.get(4).unwrap_or(&0));
        let total: u64 = vals.iter().copied().sum();
        Some((idle, total))
    };
    let cur = parse_cpu()?;
    let lock = PREV_CPU.get_or_init(|| Mutex::new(None));
    let mut prev_guard = lock.lock().ok()?;
    let prev = match *prev_guard {
        Some(p) if cur.1 > p.1 => p,
        _ => {
            // Prime first sample with a tiny 25ms delta so the very first UI fetch has a real reading
            drop(prev_guard);
            std::thread::sleep(std::time::Duration::from_millis(25));
            let cur2 = parse_cpu()?;
            let mut g2 = lock.lock().ok()?;
            *g2 = Some(cur2);
            let dt = cur2.1.saturating_sub(cur.1);
            let di = cur2.0.saturating_sub(cur.0);
            if dt == 0 {
                return Some(0);
            }
            let pct = ((dt.saturating_sub(di) as f64 / dt as f64) * 100.0).round() as i64;
            return Some(pct.clamp(0, 100) as u32);
        }
    };
    *prev_guard = Some(cur);
    let dt = cur.1.saturating_sub(prev.1);
    let di = cur.0.saturating_sub(prev.0);
    if dt == 0 {
        return Some(0);
    }
    let pct = ((dt.saturating_sub(di) as f64 / dt as f64) * 100.0).round() as i64;
    Some(pct.clamp(0, 100) as u32)
}

#[cfg(target_os = "linux")]
fn read_linux_memory_percent() -> Option<u32> {
    let raw = std::fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    let mut free_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        } else if let Some(rest) = line.strip_prefix("MemFree:") {
            free_kb = rest.split_whitespace().next().and_then(|s| s.parse().ok());
        }
    }
    let total = total_kb?;
    if total == 0 {
        return None;
    }
    let avail = avail_kb.or(free_kb)?;
    let used = total.saturating_sub(avail);
    let pct = ((used as f64 / total as f64) * 100.0).round() as i64;
    Some(pct.clamp(0, 100) as u32)
}

#[cfg(unix)]
fn read_unix_disk_percent() -> Option<u32> {
    use std::ffi::CString;
    let root = CString::new("/").ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(root.as_ptr(), &mut st) };
    if rc != 0 || st.f_blocks == 0 {
        return None;
    }
    let total = st.f_blocks as u128;
    let avail = st.f_bavail as u128;
    let used = total.saturating_sub(avail);
    let pct = ((used as f64 / total as f64) * 100.0).round() as i64;
    Some(pct.clamp(0, 100) as u32)
}

#[cfg(target_os = "macos")]
fn read_macos_memory_percent() -> Option<u32> {
    let mem_out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    let total_bytes: u64 = String::from_utf8_lossy(&mem_out.stdout).trim().parse().ok()?;
    if total_bytes == 0 {
        return None;
    }
    let vm_out = std::process::Command::new("vm_stat").output().ok()?;
    let text = String::from_utf8_lossy(&vm_out.stdout);
    let page_size: u64 = text
        .lines()
        .next()
        .and_then(|l| l.split("page size of ").nth(1))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|n| n.parse().ok())
        .unwrap_or(4096);
    let mut active = 0u64;
    let mut wired = 0u64;
    let mut compressed = 0u64;
    for line in text.lines() {
        let val = line
            .split(':')
            .nth(1)
            .and_then(|v| v.trim().trim_end_matches('.').parse::<u64>().ok())
            .unwrap_or(0);
        if line.starts_with("Pages active:") {
            active = val;
        } else if line.starts_with("Pages wired down:") {
            wired = val;
        } else if line.starts_with("Pages occupied by compressor:") {
            compressed = val;
        }
    }
    let used_bytes = active.saturating_add(wired).saturating_add(compressed).saturating_mul(page_size);
    let pct = ((used_bytes as f64 / total_bytes as f64) * 100.0).round() as i64;
    Some(pct.clamp(0, 100) as u32)
}

fn collect_host_resource_metrics() -> Value {
    let host = std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .unwrap_or_else(|| "localhost".to_string());
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    #[cfg(target_os = "linux")]
    let (cpu_percent, memory_percent, disk_percent) = (
        read_linux_cpu_percent(),
        read_linux_memory_percent(),
        read_unix_disk_percent(),
    );

    #[cfg(target_os = "macos")]
    let (cpu_percent, memory_percent, disk_percent) = {
        let cpu = std::process::Command::new("ps")
            .args(["-A", "-o", "%cpu"])
            .output()
            .ok()
            .map(|o| {
                let sum: f64 = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.trim().parse::<f64>().ok())
                    .sum();
                let cpus = std::thread::available_parallelism()
                    .map(|n| n.get() as f64)
                    .unwrap_or(1.0)
                    .max(1.0);
                ((sum / cpus).round() as i64).clamp(0, 100) as u32
            });
        (cpu, read_macos_memory_percent(), read_unix_disk_percent())
    };

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (cpu_percent, memory_percent, disk_percent): (Option<u32>, Option<u32>, Option<u32>) =
        (None, None, None);

    json!({
        "host": host,
        "cpu_percent": cpu_percent,
        "memory_percent": memory_percent,
        "disk_percent": disk_percent,
        "ts": ts,
    })
}

use lattice_ipc::ControlClient;
use lattice_ipc::tls::{
    MtlsDiscovery, build_mtls_server_config, load_mtls_discovery, load_server_pem_triplet,
    mtls_env_enabled, mtls_env_required, pqc_env_required, write_mtls_discovery,
};
use lattice_storage::MeshRbacPolicy;
use lattice_tailcat::peers::{DerpConfig, DerpMode, PrivateDerpServer};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::controller::{ClaimResult, ControllerLock, DEFAULT_CONTROLLER_LEASE_TTL, HostTokenManager};
use crate::http_ws::{HttpRequest, HttpResponse, read_http_request};

#[derive(Debug, Clone)]
pub struct HostServeConfig {
    pub bind: String,
    pub port: u16,
    pub runtime_dir: PathBuf,
    pub strict_localhost_auth: bool,
    pub max_remote_controllers: usize,
    pub allow_controller_takeover: bool,
    pub mtls_enabled: bool,
    pub mtls_required: bool,
    pub tls_dir_override: Option<PathBuf>,
    pub apply_process_sandbox: bool,
}

impl Default for HostServeConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".to_string(),
            port: 3478,
            runtime_dir: std::env::var("LATTICE_RUNTIME_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var("XDG_RUNTIME_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(|d| PathBuf::from(d).join("lattice"))
                })
                .unwrap_or_else(|| lattice_core::platform::state_dir().join("lattice").join("run")),
            strict_localhost_auth: std::env::var("LATTICE_STRICT_LOCALHOST_AUTH")
                .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false),
            max_remote_controllers: std::env::var("LATTICE_MAX_REMOTE_CONTROLLERS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1),
            allow_controller_takeover: std::env::var("LATTICE_ALLOW_CONTROLLER_TAKEOVER")
                .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
                .unwrap_or(false),
            mtls_enabled: mtls_env_enabled(),
            mtls_required: mtls_env_required(),
            tls_dir_override: None,
            apply_process_sandbox: true,
        }
    }
}

#[derive(Clone)]
pub struct HostState {
    pub runtime_dir: PathBuf,
    pub strict_localhost_auth: bool,
    pub mtls_active: bool,
    pub mtls_required: bool,
    pub token_mgr: Arc<HostTokenManager>,
    pub controller_lock: Arc<ControllerLock>,
}

impl HostState {
    pub fn new(cfg: &HostServeConfig, mtls_active: bool) -> Self {
        Self {
            runtime_dir: cfg.runtime_dir.clone(),
            strict_localhost_auth: cfg.strict_localhost_auth,
            mtls_active,
            mtls_required: cfg.mtls_required,
            token_mgr: Arc::new(HostTokenManager::init(Some(&cfg.runtime_dir))),
            controller_lock: Arc::new(ControllerLock::new(
                cfg.max_remote_controllers,
                DEFAULT_CONTROLLER_LEASE_TTL,
                cfg.allow_controller_takeover,
            )),
        }
    }

    pub fn read_control_token(&self) -> Result<String, String> {
        let path = self.runtime_dir.join("control.token");
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot stat control.token: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err("refusing symlinked control.token".to_string());
        }
        std::fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("cannot read control.token: {e}"))
    }

    pub async fn daemon_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.daemon_rpc_with_timeout(method, params, std::time::Duration::from_secs(8))
            .await
    }

    pub async fn daemon_rpc_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> Result<Value, String> {
        let mut client = ControlClient::connect_and_auth_cli(&self.runtime_dir, "web")
            .await
            .map_err(|e| format!("daemon connect/auth failed: {e}"))?;
        client
            .call_with_timeout(method, params, timeout)
            .await
            .map_err(|e| format!("daemon RPC '{method}' failed: {e}"))
    }

    /// Loads the daemon's active `MeshRbacPolicy` — **FAIL-CLOSED** on error (all toggles `false`
    /// so a daemon outage or IPC failure can never silently bypass Mesh RBAC!).
    pub async fn load_mesh_policy(&self) -> MeshRbacPolicy {
        match self.daemon_rpc("policy.get", json!({})).await {
            Ok(resp) => {
                if let Some(pol_val) = resp.get("result").and_then(|r| r.get("policy"))
                    && let Ok(parsed) = serde_json::from_value::<MeshRbacPolicy>(pol_val.clone())
                {
                    return parsed;
                }
                MeshRbacPolicy::all_disabled()
            }
            Err(_) => MeshRbacPolicy::all_disabled(),
        }
    }
}

fn is_remote_mesh_request(req: &HttpRequest) -> bool {
    req.header("x-lattice-mesh-peer").is_some()
        || req.header("x-lattice-controller-id").is_some()
        || req.header("x-lattice-controller-lease").is_some()
}

fn is_allowed_host_header(host: &str) -> bool {
    let bare = host.trim().to_ascii_lowercase();
    if bare.is_empty() {
        return true;
    }
    let host_only = if bare.starts_with('[') {
        bare.split(']')
            .next()
            .map(|s| s.trim_start_matches('['))
            .unwrap_or("")
    } else {
        bare.split(':').next().unwrap_or("")
    };
    matches!(host_only, "127.0.0.1" | "localhost" | "::1") || host_only.ends_with(".localhost")
}

fn is_allowed_origin_header(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    if o.is_empty() {
        return true;
    }
    let rest = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    is_allowed_host_header(authority)
}

fn check_security_guards(state: &HostState, req: &HttpRequest) -> Result<(), HttpResponse> {
    if let Some(host) = req.header("host")
        && !is_allowed_host_header(host)
    {
        return Err(HttpResponse::json(
            403,
            &json!({ "error": "forbidden Host header (DNS rebinding guard)" }),
        ));
    }

    // CSRF protection: reject cross-origin browser mutations & WebSocket upgrades
    let is_mutating_or_ws = matches!(req.method.as_str(), "POST" | "PUT" | "DELETE" | "PATCH")
        || req.is_websocket_upgrade();
    if is_mutating_or_ws
        && let Some(origin) = req.header("origin")
        && !is_allowed_origin_header(origin)
    {
        return Err(HttpResponse::json(
            403,
            &json!({ "error": "forbidden Origin header (CSRF guard)" }),
        ));
    }

    if is_remote_mesh_request(req)
        && let Some(m) = req.query_param("machine")
        && !m.trim().is_empty()
        && m.trim() != "local"
    {
        return Err(HttpResponse::json(
            403,
            &json!({ "error": "remote multi-hop machine pivoting is forbidden on headless host" }),
        ));
    }

    let is_probe = matches!(
        req.path.as_str(),
        "/api/health" | "/api/bridge" | "/ws/presence"
    );

    if state.strict_localhost_auth && !is_probe {
        let bearer = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")));
        if !bearer.is_some_and(|t| state.token_mgr.verify_bearer(t)) {
            return Err(HttpResponse::json(
                401,
                &json!({ "error": "strict localhost auth requires valid host.token Bearer header" }),
            ));
        }
    }

    let is_controller_route = req.path.starts_with("/api/controller/");
    if is_remote_mesh_request(req) && !is_probe && !is_controller_route {
        let cid = req
            .header("x-lattice-controller-id")
            .or_else(|| req.header("x-lattice-mesh-peer"));
        let lease_tok = req.header("x-lattice-controller-lease");
        if let Err(holder) = state.controller_lock.check_if_occupied(cid, None, lease_tok) {
            return Err(HttpResponse::json(
                409,
                &json!({
                    "error": "CONTROLLER_OCCUPIED",
                    "message": "another remote UI controller currently holds the exclusive session lock on this host",
                    "holder": holder,
                }),
            ));
        }
    }

    Ok(())
}

async fn dispatch_single_rpc(state: &HostState, req: Value) -> (u16, Value) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = req.get("method").and_then(|v| v.as_str()) else {
        return (
            400,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "missing JSON-RPC method" }
            }),
        );
    };
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let required_keys = MeshRbacPolicy::required_policies_for_rpc(method);
    let is_policy_rpc = matches!(method, "policy.get" | "policy.set" | "policy.reset");
    if !required_keys.is_empty() || is_policy_rpc {
        let policy = state.load_mesh_policy().await;
        if method == "policy.get" && !policy.policy_read {
            return (
                403,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": lattice_ipc::ERR_FORBIDDEN_SCOPE,
                        "message": "Reading machine policies is disabled (policy_read=off)",
                        "data": { "policy_key": "policy_read" }
                    }
                }),
            );
        }
        if matches!(method, "policy.set" | "policy.reset") && !policy.policy_remote_update {
            return (
                403,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": lattice_ipc::ERR_FORBIDDEN_SCOPE,
                        "message": "Remote policy updates are disabled (policy_remote_update=off)",
                        "data": { "policy_key": "policy_remote_update" }
                    }
                }),
            );
        }
        if method == "policy.set" {
            let feature = params.get("feature").and_then(|v| v.as_str()).unwrap_or("");
            let enabled = params.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
            if feature == "policy_remote_update" && enabled {
                return (
                    403,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": lattice_ipc::ERR_FORBIDDEN_SCOPE,
                            "message": "policy_remote_update can only be enabled locally via CLI",
                            "data": { "policy_key": "policy_remote_update" }
                        }
                    }),
                );
            }
        }
        for key in required_keys {
            if !policy.get_feature(key).unwrap_or(false) {
                return (
                    403,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": lattice_ipc::ERR_FORBIDDEN_SCOPE,
                            "message": format!("Mesh RBAC policy '{key}' is disabled on this machine"),
                            "data": { "policy_key": key }
                        }
                    }),
                );
            }
        }
    }

    let rpc_timeout = {
        let m = method.trim().to_ascii_lowercase();
        let req_ms = params
            .get("timeout_ms")
            .or_else(|| params.get("wait_ms"))
            .and_then(|v| v.as_u64())
            .or_else(|| {
                params
                    .get("timeout_secs")
                    .and_then(|v| v.as_u64())
                    .map(|s| s.saturating_mul(1000))
            })
            .unwrap_or(0);
        let is_long = matches!(
            m.as_str(),
            "seat.wait"
                | "msg.wait"
                | "agent.ask"
                | "session.pane.ask"
                | "session.pane.wait"
                | "queue.pull"
                | "msg.inbox"
        ) || (m == "seat.spawn" && params.get("wait").and_then(|v| v.as_bool()).unwrap_or(false));
        if is_long {
            let eff_ms = if req_ms > 0 {
                req_ms.saturating_add(15_000)
            } else {
                135_000
            };
            std::time::Duration::from_millis(eff_ms.clamp(8_000, 3_660_000))
        } else {
            std::time::Duration::from_secs(8)
        }
    };

    match state.daemon_rpc_with_timeout(method, params, rpc_timeout).await {
        Ok(mut resp) => {
            if let Some(obj) = resp.as_object_mut() {
                obj.insert("id".to_string(), id);
            }
            (200, resp)
        }
        Err(e) => (
            502,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": e }
            }),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ControllerClaimReq {
    controller_id: Option<String>,
    label: Option<String>,
    #[serde(default)]
    force_takeover: bool,
}

#[derive(Debug, Deserialize)]
struct ControllerReleaseReq {
    controller_id: Option<String>,
    lease_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DecodePairingReq {
    bundle: String,
    passphrase: String,
}

#[derive(Debug, Deserialize)]
struct DerpModeBody {
    mode: String,
    #[serde(default)]
    active_server: Option<String>,
}

fn redacted_derp_config_json(cfg: &DerpConfig) -> Value {
    json!({
        "version": cfg.version,
        "mode": cfg.mode.as_str(),
        "active_server": cfg.active_server,
        "servers": cfg.servers.iter().map(|s| s.redacted_json()).collect::<Vec<_>>(),
    })
}

fn policy_denied_http(key: &str) -> HttpResponse {
    HttpResponse::json(
        403,
        &json!({
            "error": format!("Mesh RBAC policy '{key}' is disabled on this machine"),
            "policy_key": key,
        }),
    )
}

async fn route_http(state: &HostState, req: &HttpRequest) -> HttpResponse {
    if let Err(resp) = check_security_guards(state, req) {
        return resp;
    }

    if let Some(fs_resp) = fs_api::handle_fs_route(state, req).await {
        return fs_resp;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/health") => HttpResponse::json(
            200,
            &json!({
                "ok": true,
                "host": "lattice-rust-host",
                "version": env!("CARGO_PKG_VERSION"),
                "mtls": state.mtls_active,
                "mtls_required": state.mtls_required,
            }),
        ),
        ("GET", "/api/bridge") => {
            let ping = state.daemon_rpc("system.ping", json!({})).await;
            let daemon_ok = ping
                .as_ref()
                .is_ok_and(|v| v.get("result").is_some() && v.get("error").is_none());
            let disc = load_mtls_discovery(&state.runtime_dir);
            HttpResponse::json(
                200,
                &json!({
                    "ok": true,
                    "daemon_ok": daemon_ok,
                    "protocol": "lattice-rust-host/1",
                    "version": env!("CARGO_PKG_VERSION"),
                    "headless": true,
                    "mtls": state.mtls_active || disc.as_ref().is_some_and(|d| d.enabled),
                    "mtls_required": state.mtls_required || disc.as_ref().is_some_and(|d| d.required),
                    "pqc_kx": lattice_ipc::tls::PQC_PREFERRED_KX_GROUP,
                    "pqc_required": pqc_env_required() || disc.as_ref().is_some_and(|d| d.pqc_required),
                    "controller": state.controller_lock.status(),
                }),
            )
        }
        ("GET", "/api/auth/me") => HttpResponse::json(
            200,
            &json!({
                "authenticated": true,
                "role": "web",
                "headless": true,
                "strict_localhost_auth": state.strict_localhost_auth,
            }),
        ),
        ("GET", "/api/policy") => {
            let policy = state.load_mesh_policy().await;
            if !policy.policy_read {
                return policy_denied_http("policy_read");
            }
            match state.daemon_rpc("policy.get", json!({})).await {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        HttpResponse::json(403, &json!({ "error": err }))
                    } else {
                        HttpResponse::json(200, resp.get("result").unwrap_or(&json!({})))
                    }
                }
                Err(e) => HttpResponse::json(502, &json!({ "error": e })),
            }
        }
        ("POST", "/api/rpc") | ("POST", "/api/batch") => {
            let Ok(payload) = serde_json::from_slice::<Value>(&req.body) else {
                return HttpResponse::json(400, &json!({ "error": "invalid JSON-RPC body" }));
            };
            if let Some(arr) = payload.as_array() {
                if arr.len() > 64 {
                    return HttpResponse::json(
                        400,
                        &json!({ "error": "batch exceeds maximum of 64 RPC calls" }),
                    );
                }
                let mut results = Vec::with_capacity(arr.len());
                for item in arr {
                    let (_, resp) = dispatch_single_rpc(state, item.clone()).await;
                    results.push(resp);
                }
                return HttpResponse::json(200, &Value::Array(results));
            }
            let (code, resp) = dispatch_single_rpc(state, payload).await;
            HttpResponse::json(code, &resp)
        }
        ("GET", "/api/panes") => {
            let policy = state.load_mesh_policy().await;
            if !policy.panes_view {
                return policy_denied_http("panes_view");
            }
            match state.daemon_rpc("session.list", json!({})).await {
                Ok(v) => HttpResponse::json(200, v.get("result").unwrap_or(&json!({}))),
                Err(e) => HttpResponse::json(502, &json!({ "error": e })),
            }
        }
        ("GET", "/api/dags") => {
            let policy = state.load_mesh_policy().await;
            if !policy.dags_templates {
                return policy_denied_http("dags_templates");
            }
            match state.daemon_rpc("dag.list", json!({})).await {
                Ok(v) => HttpResponse::json(200, v.get("result").unwrap_or(&json!({}))),
                Err(e) => HttpResponse::json(502, &json!({ "error": e })),
            }
        }
        ("GET", "/api/system/metrics") => {
            let policy = state.load_mesh_policy().await;
            if !policy.traces_evals_expose {
                return policy_denied_http("traces_evals_expose");
            }
            let live = collect_host_resource_metrics();
            match state.daemon_rpc("system.info", json!({})).await {
                Ok(v) => {
                    let mut out = v.get("result").cloned().unwrap_or_else(|| json!({}));
                    if let Some(obj) = out.as_object_mut() {
                        if let Some(live_obj) = live.as_object() {
                            for (k, val) in live_obj {
                                obj.insert(k.clone(), val.clone());
                            }
                        }
                    } else {
                        out = live;
                    }
                    HttpResponse::json(200, &out)
                }
                Err(_) => HttpResponse::json(200, &live),
            }
        }
        ("POST", "/api/controller/claim") => {
            let body: ControllerClaimReq =
                serde_json::from_slice(&req.body).unwrap_or(ControllerClaimReq {
                    controller_id: None,
                    label: None,
                    force_takeover: false,
                });
            let cid = body
                .controller_id
                .or_else(|| req.header("x-lattice-controller-id").map(String::from))
                .or_else(|| req.header("x-lattice-mesh-peer").map(String::from))
                .unwrap_or_else(|| "remote-ui".to_string());
            let lease_tok = req.header("x-lattice-controller-lease");
            match state
                .controller_lock
                .claim(&cid, body.label, None, lease_tok, body.force_takeover)
            {
                ClaimResult::Granted {
                    lease_token,
                    summary,
                } => HttpResponse::json(
                    200,
                    &json!({ "ok": true, "lease_token": lease_token, "holder": summary }),
                ),
                ClaimResult::Occupied { holder } => HttpResponse::json(
                    409,
                    &json!({ "ok": false, "error": "CONTROLLER_OCCUPIED", "holder": holder }),
                ),
            }
        }
        ("POST", "/api/controller/release") => {
            let body: ControllerReleaseReq =
                serde_json::from_slice(&req.body).unwrap_or(ControllerReleaseReq {
                    controller_id: None,
                    lease_token: None,
                });
            let cid = body
                .controller_id
                .as_deref()
                .or_else(|| req.header("x-lattice-controller-id"));
            let tok = body
                .lease_token
                .as_deref()
                .or_else(|| req.header("x-lattice-controller-lease"));
            let released = state.controller_lock.release(cid, tok);
            HttpResponse::json(200, &json!({ "ok": true, "released": released }))
        }
        ("POST", "/api/controller/kick") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "controller kick is restricted to the local operator" }),
                );
            }
            let evicted = state.controller_lock.kick();
            HttpResponse::json(200, &json!({ "ok": true, "evicted": evicted }))
        }
        ("GET", "/api/controller/status") => HttpResponse::json(200, &state.controller_lock.status()),
        ("POST", "/api/tls/decode-pairing-bundle") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "pairing bundle decode is restricted to the local operator" }),
                );
            }
            let Ok(body) = serde_json::from_slice::<DecodePairingReq>(&req.body) else {
                return HttpResponse::json(400, &json!({ "error": "invalid JSON body" }));
            };
            match lattice_ipc::pairing::decode_pairing_bundle(
                &body.bundle,
                Some(&body.passphrase),
            ) {
                Ok(d) => HttpResponse::json(
                    200,
                    &json!({
                        "ok": true,
                        "host_label": d.host_label,
                        "server_name": d.server_name,
                        "mtls_port": d.mtls_port,
                        "server_fingerprint_sha256": d.server_fingerprint_sha256,
                        "ca_fingerprint_sha256": d.ca_fingerprint_sha256,
                        "ca_pem": d.ca_pem,
                        "client_cert_pem": d.client_cert_pem,
                        "client_key_pem": d.client_key_pem,
                    }),
                ),
                Err(e) => HttpResponse::json(400, &json!({ "ok": false, "error": e })),
            }
        }
        ("GET", "/api/tailcat/derp") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "DERP configuration inspection is restricted to the local operator" }),
                );
            }
            let cfg = DerpConfig::load().unwrap_or_default();
            HttpResponse::json(200, &json!({ "ok": true, "config": redacted_derp_config_json(&cfg) }))
        }
        ("PUT", "/api/tailcat/derp") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "DERP configuration changes are restricted to the local operator" }),
                );
            }
            let Ok(body) = serde_json::from_slice::<DerpModeBody>(&req.body) else {
                return HttpResponse::json(400, &json!({ "error": "invalid JSON body" }));
            };
            let mode = match DerpMode::parse(&body.mode) {
                Ok(m) => m,
                Err(e) => return HttpResponse::json(400, &json!({ "error": e })),
            };
            let mut cfg = DerpConfig::load().unwrap_or_default();
            cfg.mode = mode;
            if let Some(active) = body.active_server {
                cfg.active_server = if active.trim().is_empty() { None } else { Some(active) };
            }
            if let Err(e) = cfg.validate_effective() {
                return HttpResponse::json(400, &json!({ "error": e }));
            }
            match cfg.save() {
                Ok(()) => HttpResponse::json(200, &json!({ "ok": true, "config": redacted_derp_config_json(&cfg) })),
                Err(e) => HttpResponse::json(500, &json!({ "error": e })),
            }
        }
        ("POST", "/api/tailcat/derp/servers") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "DERP server changes are restricted to the local operator" }),
                );
            }
            let Ok(srv) = serde_json::from_slice::<PrivateDerpServer>(&req.body) else {
                return HttpResponse::json(400, &json!({ "error": "invalid private DERP server JSON" }));
            };
            let mut cfg = DerpConfig::load().unwrap_or_default();
            if let Err(e) = cfg.upsert_server(srv) {
                return HttpResponse::json(400, &json!({ "error": e }));
            }
            match cfg.save() {
                Ok(()) => HttpResponse::json(200, &json!({ "ok": true, "config": redacted_derp_config_json(&cfg) })),
                Err(e) => HttpResponse::json(500, &json!({ "error": e })),
            }
        }
        ("DELETE", p) if p.starts_with("/api/tailcat/derp/servers/") => {
            if is_remote_mesh_request(req) {
                return HttpResponse::json(
                    403,
                    &json!({ "error": "DERP server deletion is restricted to the local operator" }),
                );
            }
            let id = p.trim_start_matches("/api/tailcat/derp/servers/");
            let mut cfg = DerpConfig::load().unwrap_or_default();
            let removed = cfg.remove_server(id);
            match cfg.save() {
                Ok(()) => HttpResponse::json(200, &json!({ "ok": true, "removed": removed, "config": redacted_derp_config_json(&cfg) })),
                Err(e) => HttpResponse::json(500, &json!({ "error": e })),
            }
        }
        ("POST", "/api/mesh/poll") => HttpResponse::json(200, &json!({ "ok": true, "requests": [] })),
        ("POST", "/api/mesh/result") => HttpResponse::json(200, &json!({ "ok": true })),
        _ => HttpResponse::json(404, &json!({ "error": "not found", "path": req.path })),
    }
}

async fn handle_connection<S>(
    mut stream: S,
    state: HostState,
    conn_limiter: Arc<tokio::sync::Semaphore>,
)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    loop {
        match read_http_request(&mut stream).await {
            Ok(Some(req)) => {
                if req.is_websocket_upgrade() {
                    if let Err(resp) = check_security_guards(&state, &req) {
                        let _ = resp.write_to(&mut stream).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    ws::handle_ws_upgrade(stream, state, req).await;
                    return;
                }
                let wants_close = req
                    .header("connection")
                    .is_some_and(|v| v.to_ascii_lowercase().contains("close"));
                // Adaptive keep-alive load shedding: prevent Slowloris idle sockets from saturating slots
                let keep_alive = !wants_close && conn_limiter.available_permits() > 128;
                let resp = route_http(&state, &req).await;
                if resp.write_to_with_keep_alive(&mut stream, keep_alive).await.is_err()
                    || !keep_alive
                {
                    let _ = stream.shutdown().await;
                    return;
                }
            }
            Ok(None) => {
                let _ = stream.shutdown().await;
                return;
            }
            Err((code, msg)) => {
                let _ = HttpResponse::json(code, &json!({ "error": msg }))
                    .write_to(&mut stream)
                    .await;
                let _ = stream.shutdown().await;
                return;
            }
        }
    }
}

fn load_optional_tls_acceptor(cfg: &HostServeConfig) -> Result<Option<TlsAcceptor>, String> {
    let disc = load_mtls_discovery(&cfg.runtime_dir);
    let want_mtls = cfg.mtls_enabled
        || cfg.mtls_required
        || disc.as_ref().is_some_and(|d| d.enabled || d.required);
    if !want_mtls {
        return Ok(None);
    }
    match load_server_pem_triplet(cfg.tls_dir_override.as_deref(), "ui")
        .or_else(|_| load_server_pem_triplet(cfg.tls_dir_override.as_deref(), "web"))
        .or_else(|_| load_server_pem_triplet(cfg.tls_dir_override.as_deref(), "daemon"))
    {
        Ok((ca, cert, key)) => {
            let srv_cfg = build_mtls_server_config(&ca, &cert, &key)?;
            Ok(Some(TlsAcceptor::from(srv_cfg)))
        }
        Err(e) => {
            if cfg.mtls_required || disc.as_ref().is_some_and(|d| d.required) {
                Err(format!(
                    "mTLS required on lattice-host but certificates failed to load: {e}"
                ))
            } else {
                Ok(None)
            }
        }
    }
}

/// Runs the pure-Rust headless Lattice host until Ctrl-C / SIGTERM (or `shutdown` signal).
pub async fn serve_headless_host(
    cfg: HostServeConfig,
    mut shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result<(), String> {
    let ip: IpAddr = cfg
        .bind
        .trim()
        .parse()
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let addr = SocketAddr::new(ip, cfg.port);
    let tls_acceptor = load_optional_tls_acceptor(&cfg)?;
    let mtls_active = tls_acceptor.is_some();

    let state = HostState::new(&cfg, mtls_active);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("failed to bind pure-Rust lattice-host on {addr}: {e}"))?;
    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    if mtls_active {
        let mut disc = load_mtls_discovery(&cfg.runtime_dir).unwrap_or(MtlsDiscovery {
            version: 1,
            enabled: true,
            required: cfg.mtls_required,
            pqc_required: pqc_env_required(),
            min_tls_version: "1.3".to_string(),
            bind: cfg.bind.clone(),
            control_tls_port: 0,
            pty_tls_port: 0,
            web_mtls_port: Some(bound_port),
            unix_sockets_enabled: !cfg.mtls_required,
            ca_fingerprint_sha256: String::new(),
            daemon_cert_fingerprint_sha256: String::new(),
            daemon_cert_not_after: String::new(),
            pid: std::process::id(),
            updated_at: String::new(),
        });
        disc.enabled = true;
        disc.required = disc.required || cfg.mtls_required;
        disc.web_mtls_port = Some(bound_port);
        let _ = write_mtls_discovery(&cfg.runtime_dir, &disc);
    }
    let conn_limiter = Arc::new(tokio::sync::Semaphore::new(1024));

    // Apply anti-dump + RLIMIT_CORE=0 + Linux deny-by-default seccomp allowlist after bind & TLS load!
    if cfg.apply_process_sandbox {
        lattice_sandbox::apply_rlimit_hardening();
        lattice_core::platform::harden_process_anti_dump();
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = lattice_sandbox::apply_seccomp_network_service_filter();
        }
    }

    loop {
        let accepted = if let Some(ref mut rx) = shutdown {
            tokio::select! {
                _ = rx => break,
                res = listener.accept() => res,
            }
        } else {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                res = listener.accept() => res,
            }
        };

        let (tcp, _peer) = match accepted {
            Ok(pair) => pair,
            Err(_) => continue,
        };
        let Ok(permit) = conn_limiter.clone().try_acquire_owned() else {
            drop(tcp);
            continue;
        };
        let _ = tcp.set_nodelay(true);
        let st = state.clone();
        let acceptor = tls_acceptor.clone();
        let limiter = conn_limiter.clone();

        tokio::spawn(async move {
            let _permit = permit;
            if let Some(acc) = acceptor {
                if let Ok(Ok(tls_stream)) = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    acc.accept(tcp),
                )
                .await
                {
                    handle_connection(tls_stream, st, limiter).await;
                }
            } else {
                handle_connection(tcp, st, limiter).await;
            }
        });
    }

    Ok(())
}

pub fn format_host_banner(addr: SocketAddr, mtls: bool, runtime_dir: &Path) -> String {
    let scheme = if mtls { "https (TLS 1.3 PQC mTLS)" } else { "http" };
    format!(
        "lattice pure-Rust headless host listening on {scheme}://{addr} (runtime={})",
        runtime_dir.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_exchange(addr: SocketAddr, raw_req: &str) -> (u16, String) {
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut buf)).await;
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[tokio::test]
    async fn rust_host_serves_bridge_enforces_single_controller_and_ws_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let cfg = HostServeConfig {
            bind: "127.0.0.1".to_string(),
            port,
            runtime_dir: tmp.path().to_path_buf(),
            strict_localhost_auth: false,
            max_remote_controllers: 1,
            allow_controller_takeover: false,
            mtls_enabled: false,
            mtls_required: false,
            tls_dir_override: None,
            apply_process_sandbox: false,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let srv = tokio::spawn(serve_headless_host(cfg, Some(rx)));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));

        // 1. /api/bridge returns lattice-rust-host/1
        let (st, body) = http_exchange(
            addr,
            &format!("GET /api/bridge HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(st, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["protocol"], "lattice-rust-host/1");
        assert!(tmp.path().join("host.token").is_file());

        // 2. Controller A claims exclusive lock
        let claim_a = r#"{"controller_id":"ui-alpha","label":"Alpha UI"}"#;
        let (st, body) = http_exchange(
            addr,
            &format!(
                "POST /api/controller/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{claim_a}",
                claim_a.len()
            ),
        )
        .await;
        assert_eq!(st, 200);
        let va: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(va["ok"], true);

        // 3. Controller B is rejected with 409 CONTROLLER_OCCUPIED on claim AND on /api/panes
        let claim_b = r#"{"controller_id":"ui-beta","label":"Beta UI"}"#;
        let (st_b, body_b) = http_exchange(
            addr,
            &format!(
                "POST /api/controller/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{claim_b}",
                claim_b.len()
            ),
        )
        .await;
        assert_eq!(st_b, 409);
        assert!(body_b.contains("CONTROLLER_OCCUPIED"));

        let (st_b2, body_b2) = http_exchange(
            addr,
            &format!(
                "GET /api/panes HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Lattice-Controller-Id: ui-beta\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st_b2, 409);
        assert!(body_b2.contains("CONTROLLER_OCCUPIED"));

        // 4. DNS rebinding Host header is rejected with 403
        let (st_evil, _) = http_exchange(
            addr,
            "GET /api/health HTTP/1.1\r\nHost: evil.attacker.test\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(st_evil, 403);

        // 5. Remote ?machine= pivot is rejected with 403
        let (st_piv, _) = http_exchange(
            addr,
            &format!(
                "GET /api/panes?machine=prod-db HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Lattice-Mesh-Peer: peer-1\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st_piv, 403);

        // 5b. Cross-origin CSRF POST MUST be rejected with 403
        let (st_csrf, _) = http_exchange(
            addr,
            &format!(
                "POST /api/controller/claim HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.attacker.test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert_eq!(st_csrf, 403);

        // 5c. Remote caller MUST be blocked from reading/mutating DERP config & decoding pairing bundles,
        //     and /api/panes, /api/dags, /api/policy MUST fail CLOSED (403) when daemon is unreachable!
        let (st_derp_r, _) = http_exchange(
            addr,
            &format!(
                "GET /api/tailcat/derp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Lattice-Controller-Id: ui-alpha\r\nX-Lattice-Controller-Lease: {}\r\nConnection: close\r\n\r\n",
                va["lease_token"].as_str().unwrap()
            ),
        )
        .await;
        assert_eq!(st_derp_r, 403);

        let (st_panes_fc, body_panes_fc) = http_exchange(
            addr,
            &format!("GET /api/panes HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_eq!(st_panes_fc, 403, "load_mesh_policy MUST fail closed when daemon unreachable");
        assert!(body_panes_fc.contains("panes_view"));

        // 5d. HTTP request smuggling (CL + TE conflict and duplicate Host) MUST be rejected with 400
        let (st_smug, _) = http_exchange(
            addr,
            &format!(
                "POST /api/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert_eq!(st_smug, 400);

        // 5e. Spoofing holder's public controller_id WITHOUT secret lease_token MUST fail (409)
        //     and MUST NOT be able to release the active controller's lock!
        let (st_spoof, body_spoof) = http_exchange(
            addr,
            &format!(
                "GET /api/panes HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Lattice-Controller-Id: ui-alpha\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert_eq!(st_spoof, 409, "spoofed controller_id without lease_token MUST be rejected");
        assert!(body_spoof.contains("CONTROLLER_OCCUPIED"));

        let spoof_rel = r#"{"controller_id":"ui-alpha"}"#;
        let (st_rel, body_rel) = http_exchange(
            addr,
            &format!(
                "POST /api/controller/release HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{spoof_rel}",
                spoof_rel.len()
            ),
        )
        .await;
        assert_eq!(st_rel, 200);
        let vr: Value = serde_json::from_str(&body_rel).unwrap();
        assert_eq!(
            vr["released"], false,
            "spoofed controller_id without secret lease_token MUST NOT release lock"
        );

        // 6. RFC 6455 WebSocket upgrade on /ws/presence succeeds with 101 Switching Protocols
        let mut ws_tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let ws_req = format!(
            "GET /ws/presence HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws_tcp.write_all(ws_req.as_bytes()).await.unwrap();
        let mut head_buf = [0u8; 256];
        let n = ws_tcp.read(&mut head_buf).await.unwrap();
        let head = String::from_utf8_lossy(&head_buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 101"),
            "expected 101 WebSocket upgrade, got: {head}"
        );
        assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        let _ = tx.send(());
        let _ = srv.await;
    }

    #[tokio::test]
    async fn rust_host_enforces_tls13_pqc_mtls_and_rejects_unauthenticated_clients() {
        let tmp = tempfile::tempdir().unwrap();
        let tls_dir = tmp.path().join("tls");
        lattice_ipc::x509::init_pki_dir(
            &tls_dir,
            "test-host",
            365,
            30,
            lattice_ipc::x509::KeyAlg::P256,
            true,
        )
        .expect("init PKI");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let cfg = HostServeConfig {
            bind: "127.0.0.1".to_string(),
            port,
            runtime_dir: tmp.path().to_path_buf(),
            strict_localhost_auth: false,
            max_remote_controllers: 1,
            allow_controller_takeover: false,
            mtls_enabled: true,
            mtls_required: true,
            tls_dir_override: Some(tls_dir.clone()),
            apply_process_sandbox: false,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let srv = tokio::spawn(serve_headless_host(cfg, Some(rx)));
        tokio::time::sleep(Duration::from_millis(80)).await;
        let addr = SocketAddr::from(([127, 0, 0, 1], port));

        // 1. Plaintext HTTP client MUST fail against mTLS listener
        let (st_plain, _) = http_exchange(
            addr,
            &format!("GET /api/bridge HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert_ne!(st_plain, 200, "plaintext HTTP MUST NOT succeed against mTLS host");

        // 2. Valid TLS 1.3 PQC mTLS client cert succeeds with 200 OK
        let (ca, cert, key) = lattice_ipc::tls::load_client_pem_triplet(Some(&tls_dir), "cli")
            .expect("load cli cert");
        let client_cfg = lattice_ipc::tls::build_mtls_client_config(&ca, &cert, &key)
            .expect("build mTLS client config");
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let sni = rustls_pki_types::ServerName::try_from("localhost").unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(client_cfg)
            .connect(sni, tcp)
            .await
            .expect("TLS 1.3 PQC mTLS connect");
        let req = format!(
            "GET /api/bridge HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        tls.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        tls.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200"), "expected 200 over mTLS, got: {text}");
        assert!(text.contains("\"mtls\":true"));

        let _ = tx.send(());
        let _ = srv.await;
    }
}
